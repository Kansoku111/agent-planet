import type { AgyModel, AppState, CatalogModel, CustomModel, Settings } from './types'

/**
 * Removed providers and the names their saved choices keep. A saved choice on one is never
 * moved to another route: it stays as chosen, is marked retired, and the user picks a model.
 */
const RETIRED_PROVIDERS = new Map([['openscale', 'OpenScale']])

export function isRetiredProvider(provider: string | null | undefined) {
  return Boolean(provider && RETIRED_PROVIDERS.has(provider))
}

function modelProvider(value: string | null | undefined): string | undefined {
  if (!value?.trimStart().startsWith('[')) return undefined
  try {
    const parts: unknown = JSON.parse(value)
    return Array.isArray(parts) && typeof parts[0] === 'string' ? parts[0] : undefined
  } catch {
    return undefined
  }
}

/** A saved model value (`["openscale","id"]`) on a removed provider. */
export function isRetiredModel(value: string | null | undefined) {
  return isRetiredProvider(modelProvider(value))
}

/** Command Code's two protocols use the same account. Claude Code and Codex are separate from API routes. */
export function isProviderVisible(server: Pick<AppState, 'settings'>, provider: string) {
  const key = provider === 'command-code-claude' ? 'command-code' : provider
  return server.settings.providerVisibility?.[key] !== false
}

/** Also works for saved values whose account is currently disconnected. */
export function isProviderFiltered(server: Pick<AppState, 'settings'>, value: string | null | undefined) {
  const custom = customModelOf(server.settings, value)
  return (custom ? [custom.orchestrator, custom.worker] : [value]).some((entry) => {
    const provider = modelProvider(entry)
    return provider !== undefined && !isProviderVisible(server, provider)
  })
}

/** A removed provider's name in its saved settings and history: `OpenScale（廃止）`. */
export function retiredLabel(provider: string) {
  return `${RETIRED_PROVIDERS.get(provider) ?? provider}（廃止）`
}

/** A retired model's name with its removed provider, e.g. `OpenScale / id（廃止）`. Call only when `isRetiredModel` holds. */
export function retiredModelName(value: string) {
  const [provider, id] = JSON.parse(value) as [string, string]
  return `${RETIRED_PROVIDERS.get(provider)} / ${id}（廃止）`
}

export function providerReady(server: AppState, provider: string) {
  if (provider === 'codex') return Boolean(server.accounts.codex?.signedIn)
  if (provider === 'openai-codex') return server.accounts.chatgpt.signedIn
  if (provider === 'openai') return Boolean(server.accounts.openai?.configured)
  if (provider === 'anthropic') return server.accounts.claude.configured
  if (provider === 'deepseek') return server.accounts.deepseek.configured
  if (provider === 'opencode-go') return Boolean(server.accounts.opencodeGo?.configured)
  if (provider === 'command-code' || provider === 'command-code-claude') return Boolean(server.accounts.commandCode?.configured)
  if (provider === 'local-llm') return Boolean(server.accounts.localLlm?.configured)
  return false
}

/** How a custom model (設定 → カスタムモデル) is chosen: `custom:<id>`. */
export const CUSTOM_PREFIX = 'custom:'

export function customModelOf(settings: Pick<Settings, 'customModels'> | null | undefined, value: string | null | undefined): CustomModel | undefined {
  if (!value?.startsWith(CUSTOM_PREFIX)) return undefined
  const id = value.slice(CUSTOM_PREFIX.length)
  return settings?.customModels?.find((model) => model.id === id)
}

/** Whose agent loop runs a model value; a custom model's orchestrator says which tasks take it. */
export type Harness = 'app' | 'claude' | 'codex' | 'agy'

export const HARNESS_NAME: Record<Harness, string> = { app: 'Agent Planet', claude: 'Claude Code', codex: 'Codex', agy: 'Antigravity' }

export function harnessOf(value: string): Harness {
  if (value.startsWith('claude:')) return 'claude'
  if (value.startsWith('codex:')) return 'codex'
  if (value.startsWith('agy:')) return 'agy'
  return 'app'
}

/** Both of its models can run now. */
export function customModelReady(server: AppState, custom: CustomModel) {
  return [custom.orchestrator, custom.worker].every((value) => {
    const harness = harnessOf(value)
    // Claude Code takes no account of this app's.
    if (harness === 'claude') return true
    if (harness === 'codex') return providerReady(server, 'codex')
    if (harness === 'agy') return Boolean(knownAgyModel(server, value))
    const model = server.catalog.models.find((entry) => entry.value === value)
    return Boolean(model && providerReady(server, model.provider))
  })
}

/** Shown for a task whose custom model was removed, or no longer fits its kind. */
export const UNUSABLE_CUSTOM_NAME = '使えないカスタムモデル'

/** The custom models one kind of task takes; `orchestrator` is without its prefix. */
export function harnessCustoms(server: AppState, harness: Harness) {
  return (server.settings.customModels ?? [])
    .filter((model) => harnessOf(model.orchestrator) === harness && !isProviderFiltered(server, CUSTOM_PREFIX + model.id))
    .map((model) => ({
      value: CUSTOM_PREFIX + model.id, name: model.name, ready: customModelReady(server, model),
      presetEffort: model.orchestratorEffort || undefined,
      orchestrator: harness === 'app' ? model.orchestrator : model.orchestrator.slice(harness.length + 1),
    }))
}

/** Custom models Codex leads are chosen with their orchestrator's levels. */
export function codexTaskModels(server: AppState, current?: string | null) {
  const models = server.codexModels ?? []
  return [
    ...harnessCustoms(server, 'codex').flatMap((entry) => {
      const lead = models.find((model) => model.id === entry.orchestrator)
      return (entry.ready || entry.value === current) && lead ? [{ ...lead, id: entry.value, name: entry.name, presetEffort: entry.presetEffort, isDefault: false }] : []
    }),
    ...models,
  ]
}

/** The model whose reasoning levels a choice takes: a custom model's are its orchestrator's. */
export function effortModel(settings: Pick<Settings, 'customModels'> | null | undefined, value: string | null) {
  return customModelOf(settings, value)?.orchestrator ?? value
}

/** Explicit choices win; models possibly retired are hidden by default. */
export function isModelVisible(server: Pick<AppState, 'settings'>, model: Pick<CatalogModel, 'value' | 'retired'>) {
  return server.settings.modelVisibility?.[model.value] ?? !model.retired
}

/** Keep the full catalog for settings and existing tasks; filter only new choices. */
export function visibleModels(server: AppState) {
  return server.catalog.models.filter((model) => isProviderVisible(server, model.provider) && isModelVisible(server, model))
}

/** How a worker, subagent or team child on Antigravity's `agy` is saved. */
export const AGY_PREFIX = 'agy:'

/**
 * One model of the user's AGY plan and its reasoning levels. `agy models` lists a model once per
 * level ("Gemini 4 Neon (High)", ID `…-high`); the pickers show the model and the level apart,
 * as for every other provider, and the saved choice stays the ID AGY takes.
 */
export interface AgyFamily { id: string; name: string; levels: { effort: string; id: string }[] }

const AGY_LEVELS = ['minimal', 'low', 'medium', 'high', 'xhigh', 'max']

export function agyFamilies(models: readonly AgyModel[]): AgyFamily[] {
  const families: AgyFamily[] = []
  for (const model of models) {
    const named = /^(.*\S)\s*\(([^()]+)\)$/.exec(model.name)
    const effort = named?.[2].toLowerCase().replace(/[\s-]/g, '')
    const level = named && effort && AGY_LEVELS.includes(effort) && model.id.endsWith('-' + effort)
    const id = level ? model.id.slice(0, -(effort.length + 1)) : model.id
    let family = families.find((entry) => entry.id === id)
    if (!family) families.push(family = { id, name: level ? named[1] : model.name, levels: [] })
    if (level) family.levels.push({ effort, id: model.id })
  }
  for (const family of families) family.levels.sort((a, b) => AGY_LEVELS.indexOf(a.effort) - AGY_LEVELS.indexOf(b.effort))
  return families
}

/** The family and level of an AGY model ID (without `agy:`). */
export function agySplit(families: readonly AgyFamily[], id: string | null | undefined) {
  if (!id) return null
  for (const family of families) {
    if (family.id === id && !family.levels.length) return { family, effort: null }
    const level = family.levels.find((entry) => entry.id === id)
    if (level) return { family, effort: level.effort }
  }
  return null
}

/** The ID of a family at a level: the one asked for, else medium, else its first. */
export function agyJoin(family: AgyFamily, effort: string | null | undefined) {
  const level = family.levels.find((entry) => entry.effort === effort)
    ?? family.levels.find((entry) => entry.effort === 'medium') ?? family.levels[0]
  return level?.id ?? family.id
}

/** Visibility follows the base model, not today's default level or the levels the plan lists. */
export function agyVisibilityModels(server: Pick<AppState, 'agyModels'>) {
  return agyFamilies(server.agyModels ?? []).map(({ id, name }) => ({ id, name, value: AGY_PREFIX + id }))
}

export function visibleAgyFamilies(server: Pick<AppState, 'agyModels' | 'settings'>) {
  return agyFamilies(server.agyModels ?? []).filter((family) => isModelVisible(server, { value: AGY_PREFIX + family.id }))
}

/** Look up an existing choice even if it was hidden from the menus. */
export function knownAgyModel(server: Pick<AppState, 'agyModels'> | null | undefined, value: string | null | undefined) {
  if (!value?.startsWith(AGY_PREFIX)) return undefined
  const id = value.slice(AGY_PREFIX.length)
  return server?.agyModels?.find((model) => model.id === id)
}

/** A picker has one entry per visible model, with its levels kept apart. */
export function agyModels(server: Pick<AppState, 'agyModels' | 'settings'>) {
  return visibleAgyFamilies(server).map((family) => ({
    value: AGY_PREFIX + agyJoin(family, null), name: family.name,
    ...(family.levels.length ? { levels: family.levels.map((level) => ({ effort: level.effort, value: AGY_PREFIX + level.id })) } : {}),
  }))
}

/** Claude Code's own aliases; they follow whatever model Claude Code maps them to. */
export const CLAUDE_CODE_ALIASES = [{ value: 'claude:opus', name: 'Opus' }, { value: 'claude:sonnet', name: 'Sonnet' }, { value: 'claude:haiku', name: 'Haiku' }]

/**
 * The one name every model label shows. It is the model name alone: a "Provider / " prefix
 * truncated the name in narrow pickers, and menus already group models under their provider.
 * Where the route matters (same name on two routes), show it in a heading or tooltip instead.
 * The one exception is a removed provider: its name is why the saved choice no longer works.
 * Returns null for a value nothing names, so each caller picks its own placeholder.
 */
export function modelDisplayName(server: AppState | null | undefined, value: string | null | undefined): string | null {
  if (!value) return null
  if (value.startsWith('claude:')) {
    const id = value.slice(7)
    return CLAUDE_CODE_ALIASES.find((alias) => alias.value === value)?.name
      ?? server?.catalog.models.find((model) => model.provider === 'anthropic' && model.id === id)?.name ?? id
  }
  if (value.startsWith(AGY_PREFIX)) {
    const id = value.slice(AGY_PREFIX.length)
    return knownAgyModel(server, value)?.name ?? id
  }
  if (value.startsWith(CUSTOM_PREFIX)) return customModelOf(server?.settings, value)?.name ?? null
  const model = server?.catalog.models.find((entry) => entry.value === value)
  if (model) return model.name
  if (modelProvider(value) === 'local-llm') {
    const id = JSON.parse(value)[1]
    if (typeof id === 'string') {
      const route = /^@([a-f0-9]{32}):/.exec(id)
      const local = route ? server?.settings.localConnections?.[route[1]] : server?.settings.localLlm
      const raw = route ? id.slice(route[0].length) : id
      return `${local?.name ? local.name + ' / ' : ''}${raw}（未接続）`
    }
  }
  // A saved model on a removed provider is no longer in the catalog; it keeps its name, marked retired.
  return isRetiredModel(value) ? retiredModelName(value) : null
}

/** Claude Code has its own visibility and never requires an Anthropic API key. */
export function claudeCodeModels(server: AppState) {
  const aliases = CLAUDE_CODE_ALIASES
  const listed = server.catalog.models.filter((model) => model.provider === 'anthropic')
    .map((model) => ({ ...model, value: `claude:${model.id}` }))
  return [...aliases, ...listed.filter((model) => !aliases.some((alias) => alias.value === model.value))]
    .filter((model) => isModelVisible(server, model))
}

/** A stopped endpoint must not silently send a draft to another server or paid API. */
export function localUnavailable(server: AppState, value: string | null | undefined) {
  const pair = customModelOf(server.settings, value)
  return [value, pair?.orchestrator, pair?.worker].some((id) => modelProvider(id) === 'local-llm'
    && !server.catalog.models.some((model) => model.value === id))
}

/** A visible, connected model for a new task. Never fall back to a hidden choice. */
export function pickDefaultModel(server: AppState, current: string | null): string | null {
  // Hiding a chosen provider is not consent to switch billing routes.
  if (isProviderFiltered(server, current ?? server.settings.defaultModel)) return null
  const models = visibleModels(server).filter((model) => model.provider !== 'codex')
  // Prefer available models over possibly retired ones explicitly shown by the user.
  const pick = (allowRetired: boolean) => {
    const usable = (value: string | null) => {
      const custom = customModelOf(server.settings, value)
      // One led by another harness is never the model of an ordinary task.
      if (custom) return harnessOf(custom.orchestrator) === 'app' && !isProviderFiltered(server, value) && customModelReady(server, custom) ? custom : null
      const model = models.find((entry) => entry.value === value)
      return model && providerReady(server, model.provider) && (allowRetired || !model.retired) ? model : null
    }
    if (usable(current)) return current
    const chosen = current ?? server.settings.defaultModel
    if (localUnavailable(server, chosen)) return chosen
    // A retired choice (the draft's or the default) is kept, not replaced by another route: the user picks its successor.
    if (isRetiredModel(current)) return current
    if (usable(server.settings.defaultModel)) return server.settings.defaultModel
    if (isRetiredModel(server.settings.defaultModel)) return server.settings.defaultModel
    const preferred = ['["openai-codex","gpt-6.1-sol"]', '["openai-codex","gpt-5.5"]', '["anthropic","claude-sonnet-5-5"]', '["anthropic","claude-sonnet-5"]']
    for (const value of preferred) if (usable(value)) return value
    // The public Command Code inventory includes models outside the user's plan.
    // Require an explicit choice rather than silently selecting a potentially billed model.
    return models.find((model) => !['command-code', 'command-code-claude'].includes(model.provider)
      && providerReady(server, model.provider) && (allowRetired || !model.retired))?.value ?? null
  }
  return pick(false) ?? pick(true)
}
