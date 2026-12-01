import type { AppState, CatalogModel } from './types'

/**
 * Removed providers and the names their saved choices keep. A saved choice on one is never
 * moved to another route: it stays as chosen, is marked retired, and the user picks a model.
 */
const RETIRED_PROVIDERS = new Map([['openscale', 'OpenScale']])

export function isRetiredProvider(provider: string | null | undefined) {
  return Boolean(provider && RETIRED_PROVIDERS.has(provider))
}

/** A saved model value (`["openscale","id"]`) on a removed provider. */
export function isRetiredModel(value: string | null | undefined) {
  try {
    const parts: unknown = JSON.parse(value ?? '')
    return Array.isArray(parts) && typeof parts[0] === 'string' && isRetiredProvider(parts[0])
  } catch {
    return false
  }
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

/** Explicit choices win; models possibly retired are hidden by default. */
export function isModelVisible(server: AppState, model: Pick<CatalogModel, 'value' | 'retired'>) {
  return server.settings.modelVisibility?.[model.value] ?? !model.retired
}

/** Keep the full catalog for settings and existing tasks; filter only new choices. */
export function visibleModels(server: AppState) {
  return server.catalog.models.filter((model) => isModelVisible(server, model))
}

/** How a worker, subagent or team child on Antigravity's `agy` is saved. */
export const AGY_PREFIX = 'agy:'

/** The models of the user's Antigravity plan, as the pickers offer them. */
export function agyModels(server: AppState) {
  return (server.agyModels ?? []).map((model) => ({ value: AGY_PREFIX + model.id, name: model.name }))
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
    return server?.agyModels?.find((model) => model.id === id)?.name ?? id
  }
  const model = server?.catalog.models.find((entry) => entry.value === value)
  if (model) return model.name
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

/** A visible, connected model for a new task. Never fall back to a hidden choice. */
export function pickDefaultModel(server: AppState, current: string | null): string | null {
  const models = visibleModels(server).filter((model) => model.provider !== 'codex')
  // Prefer available models over possibly retired ones explicitly shown by the user.
  const pick = (allowRetired: boolean) => {
    const usable = (value: string | null) => {
      const model = models.find((entry) => entry.value === value)
      return model && providerReady(server, model.provider) && (allowRetired || !model.retired) ? model : null
    }
    if (usable(current)) return current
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
