// Shapes shared with the Agent Planet server (crates/ad-server). Requests whose parameters and
// replies are checked by name are in rpc-methods.ts.
import type { UsageDisplay, UsageScore } from '../shared/usage-score.js'
export type { UsageScore } from '../shared/usage-score.js'

export type PermissionMode = 'read-only' | 'workspace-write' | 'danger-full-access'
export type ToolMode = 'native' | 'ptc'
export type ThreadStatus = 'idle' | 'running' | 'error'
export type Theme = 'system' | 'light' | 'dark'

export interface TaskPresetSource { kind: 'thread' | 'terminal' | 'codex' | 'agy'; id: string }
export type TaskPresetKind = 'delegate' | 'review'
export interface TaskPresetRun {
  id: string; source: TaskPresetSource; sourceGone?: boolean; kind: TaskPresetKind; title: string; workspace: string
  model: string; effort: string; permissionMode: PermissionMode; phase: string; updatedAt: number; createdAt: number
  report: string; error?: string | null; warning?: string; deliveryError?: string; deliveredAt?: number; brief?: string; parentReport?: string; score?: UsageScore
  worker?: { kind: 'thread' | 'claude'; id: string }; result?: { summary: string; remaining: string; blocker: string }
  verification?: { status: string; record: string; checks: { id: string; status: string; log: string }[] }
  changedFiles?: { path: string; status: string }[]; patch?: string; originalPatch?: string; record?: string
}

export interface CodexTaskSummary {
  handoffFrom?: string
  id: string; title: string; workspace: string; model: string | null; effort: string | null
  /** The custom model (`custom:<id>`) it runs as; `model` is its orchestrator. */
  custom?: string | null
  permissionMode: PermissionMode; sessionId: string | null
  status: 'idle' | 'running' | 'done' | 'error' | 'stopped'; pendingApproval: boolean
  createdAt: number; updatedAt: number; archived: boolean; pinned: boolean
  score?: UsageScore; team?: { id: string; childId?: string; role?: string } | null
  /** The context the last response used (Codex's `tokenUsage`). */
  usage?: { used: number; size: number } | null
  /** A worker of AB (removed 2026-11-28): kept hidden. */
  ab?: { runId: string; jobId: string } | null
}
export interface CodexQuestion {
  id: string; header: string; question: string; isOther: boolean; isSecret: boolean
  options: { label: string; description: string }[] | null
}
export interface CodexPermission { requestId: string; kind: 'command' | 'file' | 'tool' | 'user-input'; title: string; details?: string; questions?: CodexQuestion[] }
/** `isDefault`: Codex's own default model, which a new GP task starts on. */
export interface CodexModel { id: string; name: string; efforts: string[]; defaultEffort?: string; presetEffort?: string; fast?: string; isDefault?: boolean }
export type AgyStatus = 'loading' | 'missing' | 'failed' | 'ready'
/** A model of the user's Antigravity plan (`agy models`); its ID carries the reasoning level. */
export interface AgyModel { id: string; name: string }
/** How much AGY may do without asking: ACP's session modes, and the app's own full access. */
export type AgyMode = 'default' | 'accept-edits' | 'auto' | 'full-access' | 'plan'
/** A task on the user's `agy acp` (server agy-tasks/<id>.json). */
export interface AgyTaskSummary {
  handoffFrom?: string
  id: string; title: string; workspace: string; model: string | null; mode: AgyMode; sessionId: string | null
  /** The custom model (`custom:<id>`) it runs as; `model` is its orchestrator. */
  custom?: string | null
  status: '' | 'idle' | 'running' | 'done' | 'error' | 'stopped'; state: 'running' | 'idle'; pendingApproval: boolean
  createdAt: number; updatedAt: number; archived: boolean; pinned: boolean
  usage?: { used: number; size: number }; team?: { id: string; role?: string } | null
}

/** A follow-up the server keeps while a turn runs and starts when it ends. */
export interface QueuedFollowUp {
  id: string
  text: string
  images: ImageRef[]
  /** Why its turn could not be started (stays until removed). */
  error?: string
  at?: number
}

export interface ThreadSummary {
  handoffFrom?: string
  preset?: { runId: string; browser?: boolean }
  /** A worker of AB (removed 2026-11-28): kept hidden. */
  ab?: { runId: string; jobId: string }
  id: string
  title: string
  workspace: string
  model: string | null
  effort: string
  permissionMode: PermissionMode
  toolMode?: ToolMode
  sessionId: string | null
  createdAt: number
  updatedAt: number
  archived: boolean
  pinned?: boolean
  usage: { used: number; size: number } | null
  score?: UsageScore
  status: ThreadStatus
  pendingApproval: boolean
  /** Follow-ups waiting on the server for the running turn to end (newer servers only). */
  queued?: QueuedFollowUp[]
  /** The agent team this task works for: as a child ({ id, childId }), or as a GPT leader ({ id, role: 'leader' }). */
  team?: { id: string; childId?: string; role?: 'leader' }
}

/** A Claude Code task ("CL"): the user's own `claude` CLI in a terminal (server/terminals.js). */
export interface TerminalSummary {
  handoffFrom?: string
  /** The custom model (`custom:<id>`) it runs as; `model` is its orchestrator. */
  custom?: string | null
  id: string
  title: string
  workspace: string
  sessionId: string
  score?: UsageScore | null
  createdAt: number
  updatedAt: number
  archived: boolean
  pinned?: boolean
  /** `running`: the process is up; `exited`: it ended (its last screen stays); `stopped`: not started since the app started. */
  state: 'running' | 'exited' | 'stopped'
  /** From Claude Code's hooks: working on a prompt, waiting for an approval, or idle. */
  activity: 'idle' | 'running' | 'approval'
  /** Agents or commands that go on in the background after the turn ended; starting Claude Code again would end them. */
  background: number
  /** What each of them is (a command or its description, an agent type) and since when it runs. */
  backgroundWork?: BackgroundWork[]
  exitCode: number | null
  workspaceTrustRequired?: boolean
  /** Chosen in Agent Planet and passed as `claude --model` / `--effort`; null leaves Claude Code's own default. */
  model: string | null
  effort: string | null
  /** What Claude Code reports using (its hooks), also after a `/model` typed in the terminal. */
  modelInUse: string | null
  effortInUse: string | null
  /** An agent team's leader or Claude child (server/teams.js); null for a task of its own. */
  team: { id: string; role: 'leader' | 'child'; childId?: string } | null
}

/**
 * Who a team's children run on (Claude (API), DeepSeek, OpenCode Go and local: as an Rpi task on the user's API key or own server).
 * `custom`: a custom model, its id as the model; children only, on the task of its orchestrator's harness.
 */
export type TeamProvider = 'gpt' | 'codex' | 'claude' | 'claudeApi' | 'deepseek' | 'opencodeGo' | 'commandCode' | 'commandCodeClaude' | 'local' | 'agy' | 'custom'
/** Every provider can lead: Antigravity leads as an AGY task. */
export type TeamLeaderProvider = Exclude<TeamProvider, 'custom'>
export type TeamPersonalizeMode = 'off' | 'leader' | 'all'
/** `tag` names a role the leader spawns by; `harness` is what that role's children are told. */
export type TeamModelChoice = { provider: TeamProvider; model: string; effort: string | null; tag?: string | null; harness?: string | null }
export type PromptPreset = { id: string; name: string; text: string; workspace: string | null; favorite: boolean }
/** A saved set of child models and how many children may be open, to load into a team's settings. */
export type TeamPreset = { name: string; maxChildren: number; models: TeamModelChoice[] }
/** A starred role, to give a child model in any later team. */
export type TeamTag = { tag: string; harness?: string | null }
/** `removed`: the child's task was deleted on its own. */
export type TeamChildState = 'running' | 'approval' | 'idle' | 'closed' | 'error' | 'stopped' | 'removed' | 'resuming'

/** One child agent of a team: an Rpi task (GPT, Claude (API), DeepSeek) or headless Claude Code (Claude). */
export interface TeamChild {
  id: string
  name: string
  /** The job the leader gave it, shown to the user. */
  title: string
  provider: TeamProvider
  model: string
  modelName: string
  effort: string | null
  /** The role the leader started it as. */
  tag?: string | null
  /** `agent`: Claude Code run headless; its turns come with team.childTurns and `agentTurn` frames. */
  kind: 'thread' | 'agent' | 'codex'
  taskId: string | null
  state: TeamChildState
  closed: boolean
  /** Working on something the leader sent; its report goes to the leader. */
  awaiting: boolean
  /** A Claude child that has answered and still runs: what it waits for. */
  backgroundWork?: BackgroundWork[]
  /** Messages from the leader waiting for the child to be free. */
  pending: number
  /** What the user wrote to a Claude child while it worked: sent when its turn ends, or at once with "割り込む". */
  /** `error`: why the last try to hand it over failed; it stays queued. */
  followups: { id: string; text: string; error?: string | null }[]
  createdAt: number
  updatedAt: number
  reports: number
  lastReport: { at: number; kind: string; text: string } | null
}

/** Sanitized CLI auth metadata only: no credentials or account identity. */
export interface ClaudeAuthInspection {
  descriptor: {
    version: 1
    mode: 'subscription' | 'api' | 'cloud' | 'unknown' | 'logged-out'
    authMethod: string
    apiProvider: string
  }
  challenge: string | null
  confirmed: boolean
}

export interface ClaudeAuthConfirmation {
  challenge: string
  acknowledgeUnknown?: boolean
}


/** An agent team ("TM"): a Claude Code or Rpi leader and its children. */
export interface TeamSummary {
  id: string
  workspace: string
  leaderId: string
  score?: UsageScore
  /** `terminal`: Claude Code leads; `thread`: an Rpi task leads; `codex` / `agy`: a GP or AGY task leads. */
  leaderKind: 'terminal' | 'thread' | 'codex' | 'agy'
  /** The team's own settings: chosen when it started, changed in its panel since. */
  config?: TeamSettings
  toolModeBusy?: boolean
  leaderSwitchError?: string
  /** A team of eco (removed 2026-11-28): shown and deleted only. */
  retiredEco?: boolean
  createdAt: number
  updatedAt: number
  children: TeamChild[]
  /** Reports waiting to be typed into the leader, oldest first. */
  queue: { id: string; childId: string; kind: string; at: number }[]
  /** `failed`: a report did not reach the leader; `leader-stopped`: reports wait for the leader to run again. */
  delivery: 'idle' | 'delivering' | 'failed' | 'leader-stopped' | 'waiting'
  /** Children stopped at an approval: the leader (or the user) decides. */
  approvals: { id: string; childId: string; tool: string; at: number
    /** The call whole, lines kept (`tool` is it in one line); a server from before it lacks it. */
    call?: string }[]
  /** Questions the leader asked the user (ask_user) and that are not answered yet. */
  asks: { id: string; at: number; text: string; childId: string | null }[]
}

/** 設定 → エージェントチーム (server/team-config.js). */
export interface TeamSettings {
  /** Who leads a new team. */
  leaderProvider: TeamLeaderProvider
  /** A Claude Code leader's model. */
  leader: { model: string | null; effort: string | null }
  /** A GPT leader's model (null: the first GPT model of the children). */
  gptLeader: { model: string | null; effort: string | null }
  /** Leaders on other Rpi routes; older settings lack this field. */
  rpiLeader?: { provider: Exclude<TeamLeaderProvider, 'claude' | 'gpt'>; model: string; effort: string | null } | null
  toolMode?: ToolMode
  personalizeMode?: TeamPersonalizeMode
  /** The models and reasoning levels the leader may start children on. */
  models?: TeamModelChoice[]
  leaderBypass: boolean
  /** Reports that wait while the leader works reach it in one message (older saves lack it: on). */
  batchReports?: boolean
  /** Children start without the browser, desktop and image tools unless the leader asks (older saves lack it: off). */
  leanChildren?: boolean
  maxChildren: number
  /** Removed providers that earlier saved settings still turned on for children. Starting and running a team refuse while any is listed. */
  retiredProviders?: string[]
}

export interface ImageRef {
  file: string
  mimeType: string
  name: string
}

export interface PermissionOption {
  optionId: string
  name: string
  kind: 'allow_once' | 'allow_always' | 'reject_once' | 'reject_always'
}

export interface ToolItem {
  type: 'tool'
  id: string
  parentCallId?: string
  rootCallId?: string
  name: string
  kind: string
  status: 'pending' | 'in_progress' | 'completed' | 'failed'
  /**
   * Usually an object; anything else when the model's arguments were not one (a call cut off
   * mid-way arrives as its text: the server keeps it and the tool refuses it). Read it with `toolArgs`.
   */
  input?: unknown
  output?: string
  startedAt?: number
  endedAt?: number
  permission?: { requestId: string; options: PermissionOption[] }
  decision?: 'allowed' | 'rejected' | 'cancelled'
  /** The files a PTC `js` cell changed (ptc/engine/PROTOCOL.md): `{path, diff, added, removed, created?, truncated?}` each. */
  changes?: unknown
  /** How often a PTC `js` cell called each helper (ptc/engine/PROTOCOL.md): `{view: 5, sh: 1}`. */
  ops?: unknown
  /** Attachment files of the pictures the tool returned (an Rpi task's screenshots). */
  images?: string[]
}

export interface TextItem {
  type: 'agent' | 'thought'
  id: string
  text: string
  /** Claude Code's own login-expired error, not an assistant quoting it. */
  claudeLoginRequired?: true
}

export interface NoticeItem {
  type: 'notice'
  id: string
  level: 'info' | 'warning'
  text: string
}

export interface PlanItem {
  type: 'plan'
  id: string
  entries: { content: string; status: string; priority?: string }[]
}

/** A message the user added while the turn ran; the agent read it at its next step. */
export interface SteerItem {
  type: 'steer'
  id: string
  text: string
  images: ImageRef[]
  plan?: boolean
  at: number
  /** In a subagent's view: sent by another agent (its parent) rather than given as its task. */
  from?: 'agent'
}

export type TurnItem = ToolItem | TextItem | NoticeItem | PlanItem | SteerItem

export interface OutputSpeed {
  tokensPerSecond: number
  state: 'streaming' | 'paused' | 'done'
  estimated: boolean
  basis?: 'usage' | 'server'
}

/** Time breakdown of a turn (Rpi). Milliseconds; absent parts are zero. */
export interface TurnTiming {
  /** Waiting for the first output of the model requests (retries not included). */
  ttftMs: number
  generationMs: number
  toolsMs: number
  retryMs: number
  /** Model requests sent, retries included. */
  requests: number
  retries: number
}

/** A command or agent that goes on behind an answered turn. */
export interface BackgroundWork { label: string; since: number }

export interface Turn {
  id: string
  startedAt: number
  endedAt: number | null
  status: 'running' | 'done' | 'cancelled' | 'error'
  stopReason: string | null
  error: { message: string; detail?: string } | null
  /** `notification`: Claude Code took this turn on news from its background work, given as `text`. */
  user: { text: string; images: ImageRef[]; plan?: boolean; notification?: boolean }
  items: TurnItem[]
  /** While a Claude Code turn without a terminal has answered and waits for these. */
  background?: BackgroundWork[]
  usage?: TurnUsage
  totalScore?: UsageScore
  /** The cumulative GP estimate includes an unchanged, pre-fix GP turn. */
  previousLegacyEstimate?: boolean
  /** Approximate received text throughput; never a provider decoding benchmark. */
  outputSpeed?: OutputSpeed
  /** Time breakdown (Rpi; absent on engines that do not measure it and on older turns). */
  timing?: TurnTiming
}

/** The kind of ordinary task or team a side chat sits beside (server/side-chat.js; `team` is new in Agent Planet). */
export type SideChatKind = 'thread' | 'codex' | 'terminal' | 'agy' | 'team'

export interface SideChatSummary {
  kind: SideChatKind
  id: string
  engine: 'rpi' | 'codex' | 'claude' | 'agy'
  running: boolean
  model: string | null
  effort: string | null
}

/** A model and level picked for a side chat (`sideChat.send`). In a CL one, null is Claude Code's own default. */
export interface SideChatChoice {
  model: string | null
  effort: string | null
}

export type SubagentStatus = 'starting' | 'running' | 'done' | 'error' | 'cancelled' | 'stopped'

/** A subagent a task started (crates/ad-server/src/tasks/subagents). */
export interface SubagentInfo {
  /** The child's session id. */
  id: string
  /** The session that started it: the task's own, or another subagent's. */
  parentId: string | null
  depth: number
  /** The parent's tool call that started it (matches a ToolItem id). */
  callId: string | null
  label: string | null
  mode: 'one-shot' | 'continuable' | null
  title: string | null
  provider: string | null
  model: string | null
  modelName: string | null
  effort: string | null
  status: SubagentStatus
  startedAt: number | null
  updatedAt: number | null
  endedAt: number | null
  /** The task it was given. */
  prompt: string
  items: TurnItem[]
  /** A Claude Code child that has answered and still runs: what it waits for. */
  background?: BackgroundWork[]
  usage: { requests: number; input: number; output: number; cacheRead: number; cacheWrite: number; cost: number | null }
}

/** Tokens a turn consumed; `cost` (USD) only for per-token billed routes. */
export interface TurnUsage {
  requests: number
  /** False means some model responses were not observed; absent on older records. */
  requestsExact?: boolean
  /** Interrupted outcomes are counted in requests, not added to it. */
  interruptedRequests?: number
  usageIncomplete?: boolean
  reasoningIncomplete?: boolean
  input: number
  output: number
  cacheRead: number
  cacheWrite: number
  reasoning: number
  cost: number | null
  score?: UsageScore
  models: string[]
}

export interface CatalogModel {
  value: string
  provider: string
  id: string
  name: string
  description: string | null
  /** Rpi models only: the default and the largest supported size. */
  contextWindow?: number
  maxContextWindow?: number
  /** The ChatGPT account's own model list no longer has this model (OpenAI retired it). */
  retired?: boolean
  /** Codex's models (`codex:<id>`) carry an empty list, as the old catalog's entries did. */
  templates?: unknown[]
}

export interface Effort {
  value: string
  name: string
}

export interface Catalog {
  providers: Record<string, string>
  models: CatalogModel[]
  contextOptions?: number[]
  effortsByModel: Record<string, Effort[]>
  fallbackEfforts: Effort[]
}

export interface Accounts {
  chatgpt: { signedIn: boolean; email?: string | null; plan?: string | null; expiresAt?: number | null; official?: boolean; planEnabled?: boolean; needsOfficialLogin?: boolean }
  codex?: { signedIn: boolean; email?: string | null; plan?: string | null }
  /** The OpenAI API key, billed per token (apart from the ChatGPT subscription). Older servers lack it. */
  openai?: { configured: boolean; masked: string | null }
  claude: { configured: boolean; masked: string | null; workspaceId: string | null }
  deepseek: { configured: boolean; masked: string | null }
  opencodeGo?: { configured: boolean; masked: string | null }
  commandCode?: { configured: boolean; masked: string | null; modelsCheckedAt: number | null; modelsFailed: boolean; modelsSkipped: number }
  /** Configured endpoints can be offline. Only available models enter the catalog. */
  localLlm?: { configured: boolean; keyed: boolean; masked: string | null; keyedConnections?: string[] }
  claudeAdmin: { configured: boolean; masked: string | null }
  error: string | null
}

export type RouteParent = 'rpi' | 'cl' | 'gp'
/** Where a kind's subagents go: a kind of task, or Antigravity (whose own tasks have no subagents). */
export type RouteTarget = RouteParent | 'agy'
export interface SubagentRoute { target: RouteTarget; model: string | null; effort: string | null }

/** One standing instruction (設定 → パーソナライズ). Off keeps it saved; `targets.rpi` also covers Codex (GP). */
export type CustomInstructionItem = {
  id: string
  title: string
  body: string
  enabled: boolean
  /** `agy`: Antigravity (older saves lack it: off). */
  targets: { rpi: boolean; claude: boolean; agy?: boolean }
  /** Parts of model names the item is kept to, matched anywhere in the name; empty for every model. */
  models?: string[]
}

export interface Settings extends UsageDisplay {
  commandCodeZdr?: boolean
  theme: Theme
  defaultModel: string | null
  defaultEffort: string
  defaultPermissionMode: PermissionMode
  defaultToolMode?: ToolMode
  codexDefaults?: Pick<CodexTaskSummary, 'model' | 'effort' | 'permissionMode'> | null
  /** What a new AG task starts with: the last model (its ID carries the level) and mode chosen. */
  agyDefaults?: { model: string | null; mode: AgyMode | null } | null
  /** What a new side chat starts on: the last pick for each kind of task. */
  sideChatChoices?: Partial<Record<SideChatKind, SideChatChoice>>
  workspaces: string[]
  hiddenProjects?: string[]
  lastWorkspace: string | null
  notifications: boolean
  anthropicWorkspaceId: string | null
  /** Picker visibility keyed by ACP model value; missing entries are visible. */
  modelVisibility: Record<string, boolean>
  providerVisibility?: Record<string, boolean>
  browserTool: boolean
  browserHeadless: boolean
  browserKind: 'auto' | 'brave' | 'chrome' | 'edge'
  desktopTool: boolean
  imageTool: boolean
  historyTool?: boolean
  /** New Claude Code tasks start in its experimental Code Mode. */
  claudeCodeMode?: boolean
  /** Starred skill names in the Skills button's order (at most 5), shared across projects and kinds of task. */
  skillButtons?: string[]
  projectNames: Record<string, string>
  /** Sidebar tint of each project: an index into PROJECT_HUES, or -1 for none. */
  projectColors: Record<string, number>
  contextLimits: {
    'openai-codex': number | null
    anthropic: number | null
    /** Absent: inherit the provider setting. Null: use the model's own default. */
    models?: Record<string, number | null>
  }
  taskPresets?: Record<TaskPresetKind, { model: string | null; effort: string | null }> & Partial<Record<'reviewRpi' | 'reviewClaude' | 'reviewAgy' | 'reviewSelected', { model: string | null; effort: string | null }>>
  /** Global subagent switch; older saves default to enabled. */
  subagentsEnabled?: boolean
  /** Where each kind of task (Rpi, Claude Code, GP) sends its subagents; older saves have none and send them to themselves. */
  subagentRoutes?: Record<RouteParent, SubagentRoute>
  /** New Claude and GPT models come from the newest pi-ai release by themselves. */
  modelAutoUpdate: boolean
  /** Phones on the same tailnet may use the app. */
  remoteAccess: boolean
  /** Standing instructions, in the order they are listed (設定 → パーソナライズ). */
  customInstructionItems: CustomInstructionItem[]
  /** A local OpenAI-compatible server, its models, and local-only context/inference settings. */
  localLlm?: LocalLlmSettings
  localConnections?: Record<string, LocalLlmSettings>
  localMainRetired?: boolean
  /** Two models picked as one (`custom:<id>`), in the order they were added. */
  customModels?: CustomModel[]
  agentTeams: TeamSettings
  /** In the order they were first saved. */
  teamPresets?: TeamPreset[]
  promptPresets?: PromptPreset[]
  /** Starred roles, in the order they were first saved. */
  teamTags?: TeamTag[]
  /** Read only by the parent or only by the child agents of TM (server/team-harness.js). */
  tmParentHarness?: string
  tmChildHarness?: string
  /** Off keeps the text but no agent reads it; older saves default to on. */
  tmParentHarnessEnabled?: boolean
  tmChildHarnessEnabled?: boolean
}

/**
 * 設定 → カスタムモデル. The orchestrator talks with the user and briefs the worker, which does
 * the work. The orchestrator's harness determines the task kind.
 */
export interface CustomModel {
  id: string
  name: string
  orchestrator: string
  /** Initial level on selection; empty keeps the usual task behavior. */
  orchestratorEffort: string
  worker: string
  /** Empty: the worker's usual level. */
  workerEffort: string
  /** Worker calls one request may make. */
  maxCalls: number
  /** Corrections per assignment, also counted in maxCalls. */
  maxRevisions: number
  /** Run after each worker call with the task's permissions; empty runs nothing. */
  checkCommand: string
}

export type LocalLlmThinking = 'none' | 'reasoning-effort' | 'qwen' | 'qwen-chat-template' | 'deepseek'

export interface LocalLlmSettings {
  name?: string
  baseURL: string | null
  models: { id: string; contextWindow?: number; maxTokens?: number; timingsPerToken?: boolean }[]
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
  /** Added after the js tool's instructions on PTC turns (team children too). */
  ptcInstructions?: string
  contextWindow?: number | null
  maxOutput?: number | null
  thinking?: LocalLlmThinking
  /** Send back only the end of each earlier thinking text, this many characters (null: all). */
  thinkingReplayChars?: number | null
  supportsImages?: boolean
  temperature?: number | null
}

/**
 * Remote access (phones over Tailscale). A phone only learns that it is one
 * (`viewer`); the link with its token is shown on the PC.
 */
export type RemoteAccessState =
  | { enabled: true; phase: 'listening'; viewer: true }
  | {
    enabled: boolean
    phase: 'off' | 'listening' | 'no-tailscale' | 'stopped' | 'error'
    viewer?: undefined
    error: string | null
    port: number
    addresses: string[]
    dnsName: string | null
    /** Whether the Tailscale CLI answered. */
    cli: boolean
    /** The other devices on the tailnet (null without the CLI). */
    peers: { name: string; os: string; online: boolean }[] | null
    /** The Tailscale account this PC is signed in to. */
    login: string | null
    /** Windows Firewall for the phone port; null when unknown or not Windows. */
    firewall: 'allowed' | 'blocked' | 'denied' | null
    url: string | null
    qrSvg: string | null
    /** Phones connected now. */
    clients: number
  }

interface ReleaseItem {
  installed: string
  available: string | null
  error: string | null
  /** What to hand an AI agent to do the update; null without an offer or a source checkout. */
  prompt: string | null
}

/** Agent Planet's own newest release, and the update button's progress. */
export interface AppRelease {
  installed: string
  available: string | null
  /** The release page of `available`. */
  url: string | null
  /** How this install updates; null when it cannot (`npm run dev`). */
  method: 'git' | 'zip' | null
  phase: 'idle' | 'downloading' | 'installing'
  error: string | null
}

/** One of the user's own programs, which update themselves; `installed` is null when it is not found. */
export interface CliRelease {
  installed: string | null
  available: string | null
  error: string | null
  updating: boolean
}

/** Newer releases of Agent Planet, the bundled Codex, Claude Code and agy. */
export interface Updates {
  checking: boolean
  checkedAt: number | null
  /** Agent Planet runs from a git checkout (an agent can change its code). */
  source: boolean
  codex: ReleaseItem
  claude: CliRelease
  agy: CliRelease
  /** Null when package.json names no GitHub repository. */
  app: AppRelease | null
}

export interface AddedModel {
  provider: 'openai-codex' | 'anthropic' | 'opencode-go'
  id: string
  name: string
}

/** Command Code's public inventory and whether its last good list reached the picker. */
export interface CommandCodeSync {
  checkedAt: number | null
  error: boolean
  skipped: number
  checking: boolean
  applied: boolean
  applyError: boolean
}

/** Models newer than Rpi's bundled list, read from the newest pi-ai release. */
export interface ModelUpdate {
  phase: 'idle' | 'checking'
  checkedAt: number | null
  /** Newest pi-ai release on npm when last checked. */
  latest: string | null
  /** The pi-ai release the added models come from. */
  source: string | null
  error: string | null
  /** The models the last release to bring any added. */
  lastAdded: { at: number; source: string; models: AddedModel[] } | null
  /** Every model Agent Planet adds to Rpi's list now. */
  models: (AddedModel & { source: 'bundled' | 'fetched' | 'account' | 'registry' })[]
  /** The ChatGPT account's model list, which Agent Planet follows (adds from it, flags retired models). */
  account: {
    /** 'ok'; 'signed-out' without a ChatGPT sign-in; 'error' when the list could not be read; null before the first try. */
    status: 'ok' | 'signed-out' | 'error' | null
    checkedAt: number | null
    /** Models in the catalog that the account's list no longer has. */
    retired: AddedModel[]
  }
  /** List availability does not validate the API key or the plan. */
  commandCode?: CommandCodeSync
  /** OpenCode Go's list, which the picker follows; null without a saved key or with the sync off. */
  opencodeGo: {
    checkedAt: number | null
    /** The last read failed; the previous list is used. */
    error: boolean
    /** Catalog models the service no longer lists (hidden from the picker). */
    hidden: { id: string; name: string }[]
    /** Service ids still lacking a supported definition, excluding verified catalog exclusions. */
    missing: string[]
    /** Live ids absent from, or deprecated in, the official Go catalog. */
    unlisted?: string[]
    /** Last successful check of the supplemental official catalog. */
    definitionCheckedAt?: number | null
    definitionError?: boolean
  } | null
}

export type LoginState =
  | { phase: 'idle' }
  | { phase: 'starting'; method?: 'browser' | 'device' }
  | { phase: 'browser'; method?: 'browser'; url?: string }
  | { phase: 'device'; method?: 'device'; userCode: string; verificationUri: string; expiresAt?: number }
  | { phase: 'done' }
  | { phase: 'error'; message: string }

export interface AppState {
  /** `remote`: this page is a phone using remote access, not a window on the PC. */
  app: {
    version: string; platform: string; dataDir: string; myPc: string; uiBuild: string; remote: boolean
    /** Claude Code has recorded the user's consent to Code Mode. */
    codeModeConsented?: boolean
    browserOverride?: boolean
    /** What the user should know about this start, such as a damaged file that was moved aside. */
    notices?: string[]
    /** Whether PTC can be switched on: it needs Node.js (docs/ptc.md); `reason` says why not. */
    ptc?: { available: boolean; nodeVersion?: string; reason?: string }
  }
  settings: Settings
  accounts: Accounts
  catalog: Catalog
  taskPresets?: TaskPresetRun[]
  handoffs?: string[]
  threads: ThreadSummary[]
  codexTasks: CodexTaskSummary[]
  agyTasks?: AgyTaskSummary[]
  codexModels: CodexModel[]
  /** Empty when Antigravity's `agy` is not installed or has not answered yet. */
  agyModels: AgyModel[]
  /** Where the server is with the user's agy: still asking, not found, failed to list, or listed. */
  agyStatus: AgyStatus
  /** Installed `agy` version, independent of whether its models could be listed. */
  agyVersion: string | null
  terminals: TerminalSummary[]
  teams: TeamSummary[]
  runtime: Record<PermissionMode, 'stopped' | 'starting' | 'ready' | 'failed'>
  login: LoginState
  codexLogin?: LoginState
  chatgptUsage: ChatGptUsage | null
  claudeLimits: ClaudeLimits | null
  openTargets: { terminal: boolean }
  permissionModes: PermissionMode[]
  updates: Updates
  modelUpdate: ModelUpdate
  usage: UsageState
  remoteAccess: RemoteAccessState
}

/** Tokens summed over many responses; `cost` (USD) only for per-token billed models; `unpriced` counts billed responses with no known price. */
export interface UsageTotals {
  requests: number
  interruptedRequests?: number
  /** Number of requests whose token counts are unavailable. */
  usageIncomplete?: number
  input: number
  output: number
  cacheRead: number
  cacheWrite: number
  reasoning: number
  cost: number | null
  unpriced: number
}

/** Usage of Rpi tasks as each response is counted (crates/ad-server/src/ops/usage). Days are local. */
export interface LocalUsage {
  today: UsageTotals
  month: UsageTotals
  all: UsageTotals
  since: string | null
  providers: Record<string, { today: UsageTotals; month: UsageTotals; all: UsageTotals }>
  /** `billing`: a plan with limits, a bill per token, or the user's own server. */
  models: { model: string; billing: 'subscription' | 'perToken' | 'local'; month: UsageTotals; all: UsageTotals }[]
  daily: { day: string; cost: number; tokens: number; unpriced: number; usageIncomplete?: boolean }[]
  updatedAt: number
}

/** The Claude organization's billed cost (USD) from the Admin API. Days are UTC. */
export interface ClaudeCostSummary {
  today: number
  month: number
  last30: number
  all: number
  since: string | null
  models: { label: string; month: number; all: number }[]
  months: { month: string; amount: number }[]
}

export interface ClaudeCostState {
  status: 'none' | 'needs-admin' | 'ok' | 'invalid' | 'forbidden' | 'error'
  source: 'admin' | 'api' | null
  fetchedAt: number | null
  message: string | null
  summary: ClaudeCostSummary | null
}

export interface UsageState {
  local: LocalUsage | null
  claude: ClaudeCostState
}

export interface ChatGptUsageWindow {
  label: string
  seconds: number
  usedPercent: number
  resetAt: number | null
}

export type ChatGptUsage =
  | { status: 'ok'; plan: string | null; limitReached: boolean; windows: ChatGptUsageWindow[]; fetchedAt: number }
  | { status: 'signed-out' | 'expired' }
  | { status: 'error'; message: string }

/** The Claude subscription's limits as the team's last `claude -p` run reported them. */
export interface ClaudeLimits {
  status: 'ok'
  windows: ChatGptUsageWindow[]
  fetchedAt: number
}

export interface Attachment extends ImageRef {
  previewUrl: string
}
