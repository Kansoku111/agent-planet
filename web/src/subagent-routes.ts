import type { AppState, Settings } from './types'
import type { RouteParent, RouteTarget, SubagentRoute } from './types'
import { visibleAgyFamilies } from './model-selection'

export type { RouteParent, RouteTarget, SubagentRoute }

export const ROUTE_KINDS: { id: RouteParent; name: string }[] = [
  { id: 'rpi', name: 'Rpi' },
  { id: 'cl', name: 'Claude Code' },
  { id: 'gp', name: 'GP' },
]

const AGY_TARGET: { id: RouteTarget; name: string } = { id: 'agy', name: 'Antigravity' }

/** Antigravity needs a visible model to be a new target, but remains listed when already chosen. */
export function routeTargets(server: Pick<AppState, 'agyModels' | 'settings'>, chosen?: RouteTarget): { id: RouteTarget; name: string }[] {
  const agy = chosen === 'agy' || visibleAgyFamilies(server).length > 0
  return [...ROUTE_KINDS, ...(agy ? [AGY_TARGET] : [])]
}

/** Providers an Rpi subagent can run on (SUBAGENT_PROVIDERS in crates/ad-config/src/settings/update.rs); the server refuses any other. */
const RPI_PROVIDERS = ['openai-codex', 'openai', 'anthropic', 'deepseek', 'opencode-go', 'command-code', 'command-code-claude', 'local-llm']

export const DROP_TYPE = 'application/x-agent-desk-subagent'

interface Group { id: string; models: { value: string; name: string }[] }

/** The groups of the model menu that a route to `target` can use; a model belongs to one kind of task. */
export function targetGroups<T extends Group>(groups: T[], target: RouteTarget): T[] {
  const ids = target === 'cl' ? ['claude-code'] : target === 'gp' ? ['codex'] : target === 'agy' ? ['agy'] : RPI_PROVIDERS
  return groups.filter((group) => ids.includes(group.id))
}

/** The name of a saved route model, for when its account is not connected and the menu no longer lists it. */
export function savedModelName(model: string) {
  if (model.startsWith('claude:')) return model.slice(7)
  if (model.startsWith('codex:')) return model.slice(6)
  if (model.startsWith('agy:')) return model.slice(4)
  try {
    const parts: unknown = JSON.parse(model)
    if (Array.isArray(parts) && typeof parts[1] === 'string') return parts[1]
  } catch {
    // Not an Rpi model value; show it as saved.
  }
  return model
}

/** Routes as the settings hold them; an older save without routes sends every kind to itself. */
export function routesOf(settings: Pick<Settings, 'subagentRoutes'>): Record<RouteParent, SubagentRoute> {
  return settings.subagentRoutes ?? {
    rpi: { target: 'rpi', model: null, effort: null },
    cl: { target: 'cl', model: null, effort: null },
    gp: { target: 'gp', model: null, effort: null },
  }
}

/** A subagent on the Claude API is billed per token, which a ChatGPT or Claude Code user may not expect. */
export function usesClaudeApi(settings: Pick<Settings, 'subagentRoutes' | 'subagentsEnabled'>) {
  if (settings.subagentsEnabled === false) return false
  return Object.values(routesOf(settings)).some((route) => route.target === 'rpi' && route.model?.startsWith('["anthropic",'))
}
