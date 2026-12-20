// Requests whose name, parameters and reply the compiler checks at every call of `request` and
// `act`. Each has a recorded exchange in web/tests/contracts/<name>.json: the server's tests send
// its parameters and compare the reply (crates/ad-server/tests/contracts.rs), and
// web/tests/contracts.test.mjs type-checks both against the shapes here. A change on one side
// that the other does not follow fails one of them. Requests not listed are still unchecked.
import type { UsageDisplay } from '../shared/usage-score.js'
import type {
  CustomInstructionItem, CustomModel, LocalLlmThinking, PermissionMode, PromptPreset, RouteParent, Settings, SideChatKind, SubagentRoute, TeamPreset, TeamSettings, TeamTag, Theme, ToolMode,
} from './types'

type Choice = { model?: string | null; effort?: string | null }

/** Each field given replaces the saved one; `leader` and `gptLeader` merge by field (crates/ad-config/src/settings/team.rs). */
export type TeamSettingsPatch = {
  [K in keyof TeamSettings]?: K extends 'leader' | 'gptLeader' ? Partial<TeamSettings[K]> : TeamSettings[K]
}

/**
 * A change of the settings (crates/ad-config/src/settings/update.rs). The server skips names it
 * does not know, so a misspelt one would be lost without an error: these are all it takes.
 */
export type SettingsPatch = {
  theme?: Theme
  notifications?: boolean
  browserTool?: boolean
  browserHeadless?: boolean
  browserKind?: Settings['browserKind']
  desktopTool?: boolean
  imageTool?: boolean
  historyTool?: boolean
  modelAutoUpdate?: boolean
  subagentsEnabled?: boolean
  commandCodeZdr?: boolean
  claudeCodeMode?: boolean
  defaultModel?: string | null
  defaultEffort?: string
  defaultPermissionMode?: PermissionMode
  defaultToolMode?: ToolMode
  lastWorkspace?: string | null
  usageCurrency?: NonNullable<UsageDisplay['usageCurrency']>
  usdJpyRate?: number | null
  /** Merged by model. */
  modelVisibility?: Record<string, boolean>
  providerVisibility?: Record<string, boolean>
  contextLimits?: Partial<Settings['contextLimits']>
  skillButtons?: string[]
  /** Toggles by name; `skillButtons` replaces the whole list. */
  favoriteSkills?: Record<string, boolean>
  /** Merged by role; null clears a field. */
  taskPresets?: Partial<Record<keyof NonNullable<Settings['taskPresets']>, Choice>>
  /** Each kind given is replaced as a whole. */
  sideChatChoices?: Partial<Record<SideChatKind, Choice>>
  /** Merged by kind; a new target drops the model not given with it. */
  subagentRoutes?: Partial<Record<RouteParent, Partial<SubagentRoute>>>
  /** The whole list, refused unless `customInstructionItemsBase` is the list the edit started from. */
  customInstructionItems?: CustomInstructionItem[]
  customInstructionItemsBase?: CustomInstructionItem[]
  /** The whole list, refused unless `customModelsBase` is the list the edit started from. */
  customModels?: CustomModel[]
  customModelsBase?: CustomModel[]
  localLlm?: {
    connectionId?: string
    baseURL?: string | null
    models?: { id: string; contextWindow?: number | null; maxTokens?: number | null }[]
    basicTools?: boolean
    builtinMcp?: boolean
    externalMcp?: boolean
    skillCatalog?: boolean
    instructionMaxBytes?: number
    goals?: boolean
    subagents?: boolean
    webSearch?: boolean
    compactPrompt?: boolean
    aggressivePrune?: boolean
    applyPersonalize?: boolean
    customInstructions?: string
    ptcInstructions?: string
    contextWindow?: number | null
    maxOutput?: number | null
    thinking?: LocalLlmThinking
    supportsImages?: boolean
    temperature?: number | null
  }
  agentTeams?: TeamSettingsPatch
  promptPresets?: Record<string, Partial<Omit<PromptPreset, 'id'>> | null>
  /** Merged by name; null removes one. */
  teamPresets?: Record<string, Omit<TeamPreset, 'name'> | null>
  /** Merged by tag without case; null removes one. */
  teamTags?: Record<string, (Omit<TeamTag, 'tag'> & { /** The saved tag this one renames, keeping its place. */ from?: string }) | null>
  tmParentHarness?: string
  tmChildHarness?: string
  tmParentHarnessEnabled?: boolean
  tmChildHarnessEnabled?: boolean
}

export type RpcMethods = {
  'settings.update': { params: { patch: SettingsPatch }; result: { settings: Settings } }
}

export type TypedMethod = keyof RpcMethods
