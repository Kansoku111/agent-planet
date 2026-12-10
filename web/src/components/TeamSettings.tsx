import { type CSSProperties, type KeyboardEvent, useEffect, useState } from 'react'
import { ChevronRight, Plus, Tag, Trash2 } from 'lucide-react'
import { act, request, setState, startTeam, useStore } from '../store'
import type { AppState, TeamModelChoice, TeamPersonalizeMode, TeamProvider, TeamSettings as Config, TeamSummary } from '../types'
import { CUSTOM_PREFIX, agyJoin, agySplit, customModelOf, customModelReady, harnessCustoms, isRetiredModel, isRetiredProvider, knownAgyModel, retiredLabel, retiredModelName, UNUSABLE_CUSTOM_NAME, visibleAgyFamilies } from '../model-selection'
import { parseModel, pickableEfforts, workspaceLabel } from '../util'
import type { TeamSettingsPatch } from '../rpc-methods'
import { Modal } from './Modal'
import { claudeEfforts, claudeModelName } from './TerminalPickers'
import { ClaudeAuthConsent } from './ClaudeAuthConsent'
import { TeamHarness } from './TeamHarness'
import { TeamPresetMenu } from './TeamPresetMenu'
import { imeComposing } from '../drafts'
import { ModeSection } from './ModeSections'
import { FallbackSummary } from './FallbackSummary'
import { ModelField, type ModelGroup, groupsHold, holds, modelGroups } from './WorkflowModelField'
import { Dropdown, MenuDivider, MenuHeading, MenuItem } from './Popover'
import { needsClaudeAuth, type AuthConsentState } from '../team-auth-consent'
import { workflowEffortSupported, workflowLevels } from '../../shared/workflow-effort.js'
import { usageFallbackChoice } from '../../shared/usage-fallback.js'
import { MAX_CHILDREN_LIMIT, MAX_TEAM_MODELS, TEAM_ROLE_HARNESS_MAX, TEAM_TAG_MAX } from '../../shared/team-limits.js'
import { usesClaudeApi } from '../subagent-routes'
import { PtcToggle, ptcUnavailable } from './PtcToggle'

const PROVIDER_NAME: Record<TeamProvider, string> = { gpt: 'GPT', codex: 'Codex', claude: 'Claude', claudeApi: 'Claude（API）', deepseek: 'DeepSeek', opencodeGo: 'OpenCode Go', commandCode: 'Command Code', commandCodeClaude: 'Command Code（Claude）', local: 'ローカル LLM', agy: 'Antigravity', custom: 'カスタムモデル' }
type RpiProvider = 'gpt' | 'codex' | 'claudeApi' | 'deepseek' | 'opencodeGo' | 'commandCode' | 'commandCodeClaude' | 'local'
/** Each Rpi provider's models in the model list. */
const CATALOG_PROVIDER = { gpt: 'openai-codex', codex: 'codex', claudeApi: 'anthropic', deepseek: 'deepseek', opencodeGo: 'opencode-go', commandCode: 'command-code', commandCodeClaude: 'command-code-claude', local: 'local-llm' } as const
const CATALOG_TO_TEAM: Record<string, RpiProvider> = { 'openai-codex': 'gpt', codex: 'codex', anthropic: 'claudeApi', deepseek: 'deepseek', 'opencode-go': 'opencodeGo', 'command-code': 'commandCode', 'command-code-claude': 'commandCodeClaude', 'local-llm': 'local' }
const teamModelGroups = (server: AppState) => modelGroups(server, true, true).filter((group) => group.id === 'claude-code' || group.id === 'agy' || CATALOG_TO_TEAM[group.id])
/** Antigravity leads as an AGY task: its own loop, with the team's tools as an MCP server. */
const leaderGroups = (server: AppState) => teamModelGroups(server)
// A removed provider's saved choice keeps its own provider name, so it is still shown and never sent to another route.
const modelValue = (entry: { provider: TeamProvider; model: string }) => entry.provider === 'claude' ? `claude:${entry.model}` : entry.provider === 'codex' ? `codex:${entry.model}`
  : entry.provider === 'agy' ? `agy:${entry.model}` : entry.provider === 'custom' ? CUSTOM_PREFIX + entry.model
  : JSON.stringify([isRetiredProvider(entry.provider) ? entry.provider : CATALOG_PROVIDER[entry.provider], entry.model])
/** The name of a saved choice that the menu does not list: a removed provider's model is marked retired. */
const savedName = (server: AppState, entry: { provider: TeamProvider; model: string }) => entry.provider === 'claude' ? claudeModelName(server, entry.model) ?? entry.model
  : entry.provider === 'agy' ? server.agyModels?.find((model) => model.id === entry.model)?.name ?? entry.model
  : entry.provider === 'custom' ? customModelOf(server.settings, modelValue(entry))?.name ?? UNUSABLE_CUSTOM_NAME
  : isRetiredProvider(entry.provider) ? retiredModelName(modelValue(entry))
  : server.catalog.models.find((model) => model.value === modelValue(entry))?.name ?? entry.model
function pickerChoice(value: string): TeamModelChoice | null {
  if (value.startsWith('claude:')) return { provider: 'claude', model: value.slice(7), effort: null }
  if (value.startsWith('codex:')) return { provider: 'codex', model: value.slice(6), effort: null }
  if (value.startsWith('agy:')) return { provider: 'agy', model: value.slice(4), effort: null }
  if (value.startsWith(CUSTOM_PREFIX)) return { provider: 'custom', model: value.slice(CUSTOM_PREFIX.length), effort: null }
  const parsed = parseModel(value)
  const provider = parsed && CATALOG_TO_TEAM[parsed.provider]
  return parsed && provider ? { provider, model: parsed.id, effort: null } : null
}
/** A change to a team's settings, in the shape settings.update and team.create take. */
type Patch = Record<string, unknown>
type Change = (patch: Patch) => void

/**
 * A removed provider the saved settings turned on for children, or one of its models in the list: the server
 * refuses a team with either.
 */
const retiredChildBlock = (config: Config) => (config.retiredProviders?.length ?? 0) > 0
  || (config.models ?? []).some((entry) => isRetiredProvider(entry.provider))

/** The settings with every field (settings saved by an older version lack the GPT leader's). */
function fullConfig(saved: Config): Config {
  return {
    ...saved,
    leaderProvider: saved.leaderProvider ?? 'claude',
    gptLeader: saved.gptLeader ?? { model: null, effort: 'high' },
    personalizeMode: saved.personalizeMode ?? 'all',
    models: saved.models ?? [],
    retiredProviders: saved.retiredProviders ?? [],
  }
}

/** Folds a patch into a draft, one level deep (leader.effort), as the server does. */
function applyPatch(config: Config, patch: Patch): Config {
  const next: Record<string, unknown> = { ...config }
  for (const [key, value] of Object.entries(patch)) {
    next[key] = value && typeof value === 'object' && !Array.isArray(value)
      ? { ...(next[key] as object), ...value }
      : value
  }
  return next as unknown as Config
}

/** The reasoning levels of an Rpi model, as the model list knows them. */
function rpiEfforts(server: AppState, id: string | null, provider: RpiProvider = 'gpt') {
  const known = id ? server.catalog.effortsByModel[provider === 'codex' ? `codex:${id}` : JSON.stringify([CATALOG_PROVIDER[provider], id])] : undefined
  return pickableEfforts(known ?? (provider === 'codex' ? [] : server.catalog.fallbackEfforts)).map((effort) => effort.value)
}

const PROVIDER_NOTE: Record<TeamProvider, string> = {
  gpt: 'ChatGPT サブスクリプション',
  codex: 'Codex CLI のアカウント',
  claude: 'Claude Code 自身の認証と課金',
  claudeApi: 'Anthropic API（従量課金）',
  deepseek: 'DeepSeek API（従量課金）',
  opencodeGo: 'OpenCode Go サブスクリプション',
  commandCode: 'Command Code Provider API',
  commandCodeClaude: 'Command Code Provider API',
  local: '課金なし。小さく明確な作業向け',
  agy: 'Google AI プラン（agy）· フルアクセス',
  custom: '',
}

/**
 * The custom models a child may run as: an Antigravity orchestrator cannot be given its worker in a child's
 * headless run (the server refuses it too).
 */
function customGroup(server: AppState): ModelGroup[] {
  const models = [...harnessCustoms(server, 'app'), ...harnessCustoms(server, 'claude'), ...harnessCustoms(server, 'codex')]
    .filter((model) => model.ready)
    .map((model) => ({ value: model.value, name: model.name }))
  return models.length ? [{ id: 'custom', heading: 'カスタムモデル', note: '', models }] : []
}

/** The reasoning levels of a model value; a custom model's are its orchestrator's. */
function valueEfforts(server: AppState, value: string): string[] {
  const custom = customModelOf(server.settings, value)
  if (custom) return customModelReady(server, custom) ? valueEfforts(server, custom.orchestrator) : []
  if (value.startsWith('claude:')) return claudeEfforts(server, value.slice(7) || null)
  const choice = pickerChoice(value)
  return choice && !['claude', 'agy', 'custom'].includes(choice.provider) && !isRetiredProvider(choice.provider)
    ? rpiEfforts(server, choice.model, choice.provider as RpiProvider) : []
}

/** Roles compare as the server does: trimmed, without case; blank is none. */
const sameTag = (a?: string | null, b?: string | null) => (a?.trim().toLowerCase() || '') === (b?.trim().toLowerCase() || '')

/** A choice's role: a chip of its tag (a dot marks instructions), or a tag icon when it has none. */
function RoleButton({ index, entry, onRole }: { index: number; entry: TeamModelChoice; onRole: (role: { tag?: string; harness?: string }) => void }) {
  const tag = entry.tag?.trim() ?? ''
  const harness = Boolean(entry.harness?.trim())
  // The menu's own keys would take the arrows and Escape's first press from the text.
  const keep = (event: KeyboardEvent) => { if (event.key !== 'Escape') event.stopPropagation() }
  return <Dropdown placement="bottom" portal width={280} trigger={({ toggle, open }) => (
    <button type="button" className={tag ? `team-role-chip${harness ? ' has-harness' : ''}` : `icon-button team-role-button${harness ? ' active' : ''}`}
      title={tag ? undefined : 'タグ'} aria-label={`モデル ${index + 1}のタグ${tag ? `: ${tag}` : ''}`} aria-haspopup="dialog" aria-expanded={open} onClick={toggle}>
      {tag || <Tag size={13} />}
    </button>
  )}>
    {(close) => <div className="team-role-edit">
      <input value={entry.tag ?? ''} maxLength={TEAM_TAG_MAX} placeholder="タグ（例: レビュー）" aria-label="タグ" autoFocus
        onChange={(event) => onRole({ tag: event.target.value })}
        onKeyDown={(event) => { keep(event); if (event.key === 'Enter' && !imeComposing(event)) { event.preventDefault(); close() } }} />
      <textarea value={entry.harness ?? ''} maxLength={TEAM_ROLE_HARNESS_MAX} rows={4} placeholder="この役の子への指示（任意）" aria-label="タグのハーネス"
        onChange={(event) => onRole({ harness: event.target.value })} onKeyDown={keep} />
    </div>}
  </Dropdown>
}

/** The children's models, several chosen in one menu; each keeps its own effort. */
function ChildModels({ server, config, onChange }: { server: AppState; config: Config; onChange: Change }) {
  const codexSignedIn = Boolean(server.accounts.codex?.signedIn)
  const codexModelCount = server.codexModels.length
  useEffect(() => {
    // Idle shutdown clears Codex's catalog; opening team settings must relearn it.
    if (codexSignedIn && !codexModelCount) void request('codex.models').catch(() => {})
  }, [codexSignedIn, codexModelCount])
  const models = config.models ?? []
  const groups = [...teamModelGroups(server), ...customGroup(server)]
  const families = visibleAgyFamilies(server)
  // An unavailable selection may still be removed; a hidden AG model appears only in its own row.
  const missing = Array.from(new Map(models.filter((entry) => !groupsHold(groups, modelValue(entry)) && !knownAgyModel(server, modelValue(entry)))
    .map((entry) => [modelValue(entry), entry])).values())
  if (missing.length) groups.unshift({ id: 'current', heading: '選択済み', note: '', models: missing.map((entry) => ({
    value: modelValue(entry), name: savedName(server, entry),
  })) })
  const selected = models.map(modelValue)
  const toggle = (model: { value: string; levels?: { effort: string; value: string }[] }) => {
    if (selected.some((value) => holds(model, value))) {
      onChange({ models: models.filter((entry) => !holds(model, modelValue(entry))) })
      return
    }
    const chosen = pickerChoice(model.value)
    if (chosen && models.length < MAX_TEAM_MODELS) onChange({ models: [...models, chosen] })
  }
  return <section className="account-card team-models">
    <div className="account-head"><h3>子のモデル <span className="muted">{models.length} / {MAX_TEAM_MODELS}</span></h3>
      <div className="team-models-actions">
        <TeamPresetMenu presets={server.settings.teamPresets ?? []} config={config} onChange={onChange} />
        <Dropdown placement="bottom" portal width={300} trigger={({ toggle, open }) => (
          <button type="button" className="button ghost" aria-haspopup="menu" aria-expanded={open} onClick={toggle}><Plus size={14} /> モデルを選択</button>
        )}>
          {() => <div className="menu-scroll">
            {groups.map((group, index) => <div key={group.id}>
              {index > 0 && <MenuDivider />}
              <MenuHeading>{group.heading}<span className="menu-heading-note">{group.note}</span></MenuHeading>
              {group.status && <MenuItem label={group.status} disabled onSelect={() => {}} />}
              {group.empty && <MenuItem label={group.empty} disabled onSelect={() => {}} />}
              {group.models.map((model) => <MenuItem key={model.value} label={model.name} checkable selected={selected.some((value) => holds(model, value))}
                disabled={!selected.some((value) => holds(model, value)) && models.length >= MAX_TEAM_MODELS} onSelect={() => toggle(model)} />)}
            </div>)}
          </div>}
        </Dropdown>
      </div>
    </div>
    {models.map((entry, index) => {
      const value = modelValue(entry)
      // The same model and level may come again under another role.
      const used = new Set(models.filter((other, i) => i !== index && modelValue(other) !== value && sameTag(other.tag, entry.tag)).map(modelValue))
      const choices = groups.map((group) => ({ ...group, models: group.models.filter((model) => holds(model, value) || ![...used].some((other) => holds(model, other))) })).filter((group) => group.models.length)
      const currentName = knownAgyModel(server, value)?.name
      if (!groupsHold(choices, value) && !currentName) {
        choices.unshift({ id: 'current', heading: '選択済み', note: '', models: [{ value, name: savedName(server, entry) }] })
      }
      // A removed provider's row keeps its saved level: no other level is offered for it, so its level cannot change.
      const family = entry.provider === 'agy' ? agySplit(families, entry.model)?.family : undefined
      const levels = family ? family.levels.map((level) => level.effort) : isRetiredProvider(entry.provider) || entry.provider === 'agy' ? [] : entry.provider === 'claude' ? claudeEfforts(server, entry.model) : valueEfforts(server, value)
      const otherEfforts = new Set(family
        ? models.filter((other, i) => i !== index && other.provider === 'agy' && agySplit(families, other.model)?.family === family && sameTag(other.tag, entry.tag)).map((other) => agySplit(families, other.model)?.effort ?? null)
        : models.filter((other, i) => i !== index && modelValue(other) === value && sameTag(other.tag, entry.tag)).map((other) => other.effort ?? null))
      const currentEffort = family ? agySplit(families, entry.model)?.effort ?? null : entry.effort ?? null
      const currentLevel = levels.indexOf(currentEffort ?? '')
      const nextEffort = [...levels.slice(currentLevel + 1), ...levels.slice(0, currentLevel + 1)]
        .find((level) => level !== currentEffort && !otherEfforts.has(level))
      const duplicate = <button type="button" className="icon-button team-model-duplicate"
        title={models.length >= MAX_TEAM_MODELS ? `モデルは${MAX_TEAM_MODELS}個まで` : nextEffort ? '別の推論レベルで追加' : '追加できる推論レベルがありません'}
        aria-label={`モデル ${index + 1}を別の推論レベルで追加`} disabled={models.length >= MAX_TEAM_MODELS || !nextEffort}
        onClick={() => {
          if (nextEffort && models.length < MAX_TEAM_MODELS) onChange({ models: [...models.slice(0, index + 1), family ? { ...entry, model: agyJoin(family, nextEffort) } : { ...entry, effort: nextEffort }, ...models.slice(index + 1)] })
        }}><Plus size={14} /></button>
      return <div className="team-model-row" key={`${value}:${index}`}>
        <ModelField wheel={false} label={`モデル ${index + 1}`} labelAction={<>{duplicate}<RoleButton index={index} entry={entry}
          onRole={(role) => onChange({ models: models.map((model, i) => i === index ? { ...model, ...role } : model) })} /></>} value={value} groups={choices} currentName={currentName} disabled={false} effort={entry.effort ?? ''}
          effortsKnown={entry.provider !== 'codex' || server.catalog.effortsByModel[value] !== undefined}
          efforts={levels} unavailableEfforts={Array.from(otherEfforts, (level) => level ?? '')} allowDefaultEffort
          onChange={(next) => {
            if (next === value) return
            const chosen = pickerChoice(next)
            // The role stays with the row when its model changes.
            if (chosen && !used.has(next)) onChange({ models: models.map((model, i) => i === index ? { ...model, ...chosen } : model) })
          }}
          onEffort={(effort) => {
            if (!otherEfforts.has(effort || null)) onChange({ models: models.map((model, i) => i === index ? { ...model, effort: effort || null } : model) })
          }} />
        <button type="button" className="icon-button" title="削除" aria-label={`モデル ${index + 1}を削除`}
          onClick={() => onChange({ models: models.filter((_, i) => i !== index) })}><Trash2 size={15} /></button>
      </div>
    })}
    {models.some((model) => isRetiredProvider(model.provider)) && <p className="team-warning">OpenScale は廃止されました。該当の子を削除し、選び直してください。</p>}
    {models.some((model) => model.provider === 'claudeApi') && <p className="team-warning">Claude（API）は従量課金です。並列数や長い会話で費用が増えます。</p>}
  </section>
}

/** How a leader of this model runs: a change to another runtime carries an excerpt of the conversation (server's rule). */
const leaderRuntime = (model: string): TeamSummary['leaderKind'] => model.startsWith('claude:') ? 'terminal' : model.startsWith('agy:') ? 'agy' : 'thread'

/** A GPT leader without a model of its own leads with the first GPT model of the children (server's rule). */
const gptLeaderModel = (config: Config) => config.gptLeader.model ?? config.models?.find((entry) => entry.provider === 'gpt')?.model ?? null

/** A leader's existing choice is kept even when it is hidden or not connected. */
function LeaderSection({ server, config, onChange }: { server: AppState; config: Config; onChange: Change }) {
  const provider = config.leaderProvider
  const model = provider === 'claude' ? config.leader.model : provider === 'gpt'
    ? gptLeaderModel(config)
    : config.rpiLeader?.model ?? null
  const effort = provider === 'claude' ? config.leader.effort : provider === 'gpt' ? config.gptLeader.effort : config.rpiLeader?.effort ?? null
  const value = provider === 'claude' ? modelValue({ provider, model: model ?? '' }) : model ? modelValue({ provider, model }) : ''
  const groups = leaderGroups(server)
  const currentName = knownAgyModel(server, value)?.name
  if (value && !groupsHold(groups, value) && !currentName) {
    const name = provider === 'claude' ? claudeModelName(server, model ?? null) ?? 'Claude Code の既定'
      : model ? savedName(server, { provider, model }) : ''
    groups.unshift({ id: 'current', heading: '選択済み', note: '', models: [{ value, name }] })
  }
  const levels = provider === 'claude' ? claudeEfforts(server, model ?? null) : provider === 'agy' ? [] : rpiEfforts(server, model ?? null, provider)
  return (
    <section className="account-card">
      <div className="team-leader-picker">
        <ModelField wheel={false} label="リーダー" value={value} groups={groups} currentName={currentName} disabled={false} effort={effort ?? ''} efforts={levels} allowDefaultEffort allowClearUnavailableEffort
          onChange={(next) => {
            if (next === value) return
            const chosen = pickerChoice(next)
            if (!chosen) return
            if (chosen.provider === 'claude') onChange({ leaderProvider: 'claude', leader: { model: chosen.model, effort: null } })
            else if (chosen.provider === 'gpt') onChange({ leaderProvider: 'gpt', gptLeader: { model: chosen.model, effort: null } })
            else onChange({ leaderProvider: chosen.provider, rpiLeader: chosen })
          }}
          onEffort={(next) => onChange(provider === 'claude' ? { leader: { effort: next || null } }
            : provider === 'gpt' ? { gptLeader: { effort: next || null } } : { rpiLeader: { effort: next || null } })} />
        {isRetiredProvider(provider) && <p className="team-warning">OpenScale は廃止されました。リーダーを選び直してください。</p>}
        <p className="muted">{isRetiredProvider(provider) ? retiredLabel(provider) : PROVIDER_NOTE[provider]}{provider === 'gpt' && !server.accounts.chatgpt.signedIn && ' · 要サインイン'}</p>
      </div>
    </section>
  )
}

/** A running team's leader: Claude Code, an Rpi model or Antigravity (a Codex leader is not switched). */
function TeamLeaderField({ server, value, effort, disabled, onChange }: { server: AppState; value: string; effort: string; disabled: boolean; onChange: (model: string, effort: string) => void }) {
  const groups = leaderGroups(server).filter((group) => group.id !== 'codex')
  const currentName = knownAgyModel(server, value)?.name
  if (!groupsHold(groups, value) && !currentName) {
    const name = value.startsWith('claude:') ? claudeModelName(server, value.slice(7) || null) ?? 'Claude Code の既定'
      : value.startsWith('agy:') ? value.slice(4) || 'AGY の既定'
      : isRetiredModel(value) ? retiredModelName(value) : server.catalog.models.find((entry) => entry.value === value)?.name ?? value
    groups.unshift({ id: 'current', heading: '選択済み', note: '', models: [{ value, name }] })
  }
  const efforts = (model: string) => valueEfforts(server, model)
  return (
    <section className="account-card">
      <div className="team-leader-picker">
        <ModelField wheel={false} label="リーダー" value={value} groups={groups} currentName={currentName} disabled={disabled} effort={effort} efforts={efforts(value)} allowDefaultEffort allowClearUnavailableEffort
          onChange={(next) => { if (next !== value) onChange(next, '') }}
          onEffort={(next) => onChange(value, next || '')} />
        {isRetiredModel(value) && <p className="team-warning">OpenScale は廃止されました。リーダーを選び直してください。</p>}
      </div>
    </section>
  )
}

function ChildCount({ config, onChange }: { config: Config; onChange: Change }) {
  return (
    <div className="setting compact">
      <div>
        <h3>同時に動かせる子の数</h3>
        <p className="muted">完了（close）した子は数えません。</p>
      </div>
      <select data-no-wheel value={config.maxChildren} onChange={(event) => onChange({ maxChildren: Number(event.target.value) })} aria-label="同時に動かせる子の数">
        {Array.from({ length: MAX_CHILDREN_LIMIT }, (_, index) => index + 1).map((count) => <option key={count} value={count}>{count} 人まで</option>)}
      </select>
    </div>
  )
}

function BypassSwitch({ config, onChange }: { config: Config; onChange: Change }) {
  return (
    <div className="setting compact">
      <div>
        <h3>リーダーも承認なしで動かす</h3>
        <p className="muted">子は常に承認なしで動きます。</p>
      </div>
      <label className="switch">
        <input type="checkbox" checked={config.leaderBypass} onChange={(event) => onChange({ leaderBypass: event.target.checked })}
          aria-label="リーダーも承認なしで動かす" />
        <span />
      </label>
    </div>
  )
}

/** Saved settings that still use a removed provider for children: the team cannot start or run until the user removes it. */
function RetiredOn({ config, onChange }: { config: Config; onChange: Change }) {
  if (!config.retiredProviders?.length) return null
  return (
    <section className="account-card">
      <div className="setting compact">
        <p className="team-warning">OpenScale は廃止されました。以前の設定から外すまで、チームの開始も子の起動もできません。</p>
        <button type="button" className="button" onClick={() => onChange({ retiredProviders: [] })}>外す</button>
      </div>
    </section>
  )
}

function LeanChildrenSwitch({ config, onChange }: { config: Config; onChange: Change }) {
  return (
    <Switch title="子のツールを絞る" note="ブラウザ・画面操作・画像生成は必要な子にだけ渡します。ウェブ検索は残します。"
      checked={config.leanChildren === true} onChange={(value) => onChange({ leanChildren: value })} />
  )
}

function Switch({ title, note, checked, onChange }: { title: string; note: string; checked: boolean; onChange: (value: boolean) => void }) {
  return (
    <div className="setting compact">
      <div>
        <h3>{title}</h3>
        <p className="muted">{note}</p>
      </div>
      <label className="switch">
        <input type="checkbox" checked={checked} onChange={(event) => onChange(event.target.checked)} aria-label={title} />
        <span />
      </label>
    </div>
  )
}

const PERSONALIZE_OPTIONS: { value: TeamPersonalizeMode; label: string; note: string }[] = [
  { value: 'off', label: 'なし', note: '親・子に適用しません' },
  { value: 'leader', label: '親のみ', note: 'リーダーだけに適用します' },
  { value: 'all', label: 'すべて', note: 'リーダー・子に適用します' },
]

function TeamPersonalizeSlider({ value, disabled = false, onChange }: {
  value: TeamPersonalizeMode
  disabled?: boolean
  onChange: (value: TeamPersonalizeMode) => void
}) {
  const index = Math.max(0, PERSONALIZE_OPTIONS.findIndex((option) => option.value === value))
  const current = PERSONALIZE_OPTIONS[index]
  const pickAt = (clientX: number, rect: DOMRect) => {
    if (!rect.width) return
    const next = Math.min(PERSONALIZE_OPTIONS.length - 1, Math.max(0, Math.floor(((clientX - rect.left) / rect.width) * PERSONALIZE_OPTIONS.length)))
    if (PERSONALIZE_OPTIONS[next].value !== value) onChange(PERSONALIZE_OPTIONS[next].value)
  }
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (disabled) return
    const delta = event.key === 'ArrowRight' || event.key === 'ArrowDown' ? 1
      : event.key === 'ArrowLeft' || event.key === 'ArrowUp' ? -1 : null
    const next = delta !== null ? Math.min(PERSONALIZE_OPTIONS.length - 1, Math.max(0, index + delta))
      : event.key === 'Home' ? 0
        : event.key === 'End' ? PERSONALIZE_OPTIONS.length - 1
          : null
    if (next === null) return
    event.preventDefault()
    if (next !== index) onChange(PERSONALIZE_OPTIONS[next].value)
    const buttons = event.currentTarget.querySelectorAll<HTMLButtonElement>('button[role="radio"]')
    buttons[next]?.focus()
  }
  return (
    <div className="setting compact">
      <div>
        <h3>パーソナライズ</h3>
        <p className="muted">{current.note}</p>
      </div>
      <div
        className={`tri-slider ${value === 'off' ? 'tri-slider-off' : ''}`}
        style={{ '--tri-index': index } as CSSProperties}
        role="radiogroup"
        aria-label="パーソナライズの適用範囲"
        onKeyDown={onKeyDown}
        onPointerDown={(event) => {
          if (disabled || event.button !== 0) return
          pickAt(event.clientX, event.currentTarget.getBoundingClientRect())
        }}
        onPointerMove={(event) => {
          if (disabled || (event.buttons & 1) === 0) return
          if (!event.currentTarget.hasPointerCapture?.(event.pointerId)) event.currentTarget.setPointerCapture?.(event.pointerId)
          pickAt(event.clientX, event.currentTarget.getBoundingClientRect())
        }}
      >
        <span className="tri-slider-thumb" aria-hidden="true" />
        {PERSONALIZE_OPTIONS.map((option) => (
          <button
            key={option.value}
            type="button"
            role="radio"
            aria-checked={option.value === value}
            tabIndex={option.value === value ? 0 : -1}
            disabled={disabled}
            className={option.value === value ? 'on' : ''}
            onClick={() => onChange(option.value)}
          >
            {option.label}
          </button>
        ))}
      </div>
    </div>
  )
}

/**
 * TM: starts a team in a folder with the choices made here. They start from
 * the last team's, and the next team starts from these.
 */
export function TeamStartDialog({ workspace }: { workspace: string }) {
  const server = useStore((state) => state.server)
  const [draft, setDraft] = useState<Config | null>(() => (server?.settings.agentTeams ? fullConfig(server.settings.agentTeams) : null))
  const [details, setDetails] = useState(false)
  const [starting, setStarting] = useState(false)
  const [auth, setAuth] = useState<AuthConsentState>({ ready: false })
  const [authRevision, setAuthRevision] = useState(0)
  const close = () => setState({ teamStart: null })
  if (!server || !draft) return null
  const change: Change = (patch) => setDraft((current) => (current ? applyPatch(current, patch) : current))
  const leaderModel = draft.leaderProvider === 'claude' ? draft.leader.model : draft.leaderProvider === 'gpt' ? gptLeaderModel(draft) : draft.rpiLeader?.model
  const leaderValue = leaderModel ? modelValue({ provider: draft.leaderProvider, model: leaderModel }) : draft.leaderProvider === 'claude' ? 'claude:' : ''
  const shared = Array.isArray(server.settings.usageFallbackRoutes)
  const target = shared ? usageFallbackChoice(server.settings.usageFallbackRoutes, leaderValue) : null
  const fallback = shared ? target?.model ?? '' : draft.leaderFallback ?? ''
  const effort = shared ? target?.effort ?? '' : draft.fallbackEffort ?? ''
  const needsAuth = needsClaudeAuth({ ...draft, leaderFallback: fallback }, undefined, server.settings.customModels) || Boolean(server.settings.usageFallbackRoutes?.some((route) => route.model.startsWith('claude:')))
  // Then the consent has to say that it is for the fallback, which this dialog does not show.
  const fallbackOnlyAuth = !needsClaudeAuth({ ...draft, leaderFallback: '' }, undefined, server.settings.customModels)
  const noFallback = draft.leaderProvider === 'codex'
  const fallbackReady = !fallback || (!noFallback && !fallback.startsWith('agy:') && !fallback.startsWith('codex:') && fallback !== leaderValue && groupsHold(teamModelGroups(server), fallback) && workflowEffortSupported(effort, workflowLevels(server.catalog, fallback)))
  // A retired leader, or the children's removed settings, must be fixed first: nothing is started in its place.
  const blocked = isRetiredProvider(draft.leaderProvider) || retiredChildBlock(draft)
  const start = async () => {
    if (!fallbackReady || blocked || (needsAuth && !auth.ready)) return
    setStarting(true)
    const started = await startTeam(workspace, draft, needsAuth ? auth.confirmation : undefined)
    setStarting(false)
    if (started) close()
    else if (needsAuth) { setAuth({ ready: false }); setAuthRevision((value) => value + 1) }
  }
  return (
    <Modal title="エージェントチームを始める" onClose={close} width={620} className="team-start-modal">
      <div className="team-start-body">
        <p className="muted">
          フォルダ: <strong>{workspaceLabel(workspace, server.app.myPc, server.settings.projectNames)}</strong>。
          前回のチームの選び方が入っています。このまま始めても、ここで変えてもかまいません。
        </p>
        <p className="muted">Claude の自動処理には「Claude（API）」の子を推奨します。選択は自動で変更せず、API 利用は従量課金です。</p>
        <LeaderSection server={server} config={draft} onChange={change} />
        {/* The fallback is not shown here; only a choice that keeps the team from starting is. */}
        {!fallbackReady && <p className="team-warning">
          {noFallback ? `${PROVIDER_NAME[draft.leaderProvider]}リーダーは利用上限時の切り替えに対応していないため` : '利用上限時の切り替え先が使えないため'}、始められません。
          <button type="button" className="link-button" onClick={() => setState({ settingsOpen: 'models' })}>設定 → モデルを開く</button>
        </p>}
        <section className="account-card">
          <ChildCount config={draft} onChange={change} />
          <LeanChildrenSwitch config={draft} onChange={change} />
          <TeamPersonalizeSlider value={draft.personalizeMode ?? 'all'} disabled={starting} onChange={(personalizeMode) => change({ personalizeMode })} />
          {/* As in the old app: the team's own tasks (a task leader, task children) use it. */}
          <PtcToggle mode={draft.toolMode} disabled={starting} unavailable={ptcUnavailable(server)} onChange={(toolMode) => change({ toolMode })} />
        </section>
        <RetiredOn config={draft} onChange={change} />
        <ChildModels server={server} config={draft} onChange={change} />
        {!draft.models?.length && <p className="team-warning">子に使うモデルを少なくとも一つ選んでください。</p>}
        <button type="button" className={`link-button team-start-details ${details ? 'open' : ''}`} onClick={() => setDetails(!details)}>
          <ChevronRight size={13} /> 詳しい設定
        </button>
        {details && (
          <section className="account-card">
            <BypassSwitch config={draft} onChange={change} />
          </section>
        )}
        {needsAuth && <ClaudeAuthConsent key={authRevision} workspace={workspace} fallback={fallbackOnlyAuth} onChange={setAuth} />}
      </div>
      <div className="modal-actions">
        <button type="button" className="button" onClick={close}>キャンセル</button>
        <button type="button" className="button primary" disabled={starting || !draft.models?.length || !fallbackReady || blocked || (needsAuth && !auth.ready)} onClick={() => void start()}>始める</button>
      </div>
    </Modal>
  )
}

/**
 * A running team's own settings (from its panel): its leader, the children's
 * models, and how many may be open.
 */
export function TeamConfigDialog({ team, onClose }: { team: TeamSummary; onClose: () => void }) {
  const server = useStore((state) => state.server)
  const [draft, setDraft] = useState<Config | null>(() => (team.config ? fullConfig(team.config) : null))
  const [saving, setSaving] = useState(false)
  const [auth, setAuth] = useState<AuthConsentState>({ ready: false })
  const [authRevision, setAuthRevision] = useState(0)
  const [leaderChoice, setLeaderChoice] = useState<{ model: string; effort: string } | null>(null)
  if (!server) return null
  if (!draft) {
    return (
      <Modal title="このチームの設定" onClose={onClose}>
        <p className="muted">Agent Planet を起動し直すと使えます。</p>
      </Modal>
    )
  }
  const change: Change = (patch) => setDraft((current) => (current ? applyPatch(current, patch) : current))
  const leaderThread = team.leaderKind === 'thread' ? server.threads.find((entry) => entry.id === team.leaderId) : undefined
  const leaderTerminal = team.leaderKind === 'terminal' ? server.terminals.find((entry) => entry.id === team.leaderId) : undefined
  const leaderAgy = team.leaderKind === 'agy' ? server.agyTasks?.find((entry) => entry.id === team.leaderId) : undefined
  const currentLeader = team.leaderKind === 'thread' ? leaderThread?.model
    : team.leaderKind === 'terminal' ? 'claude:' + (leaderTerminal?.model ?? '')
    : leaderAgy ? 'agy:' + (leaderAgy.model ?? '') : undefined
  const currentEffort = (team.leaderKind === 'thread' ? leaderThread?.effort : leaderTerminal?.effort) || ''
  // A Codex leader stays as it started (the server does not switch it).
  // A leader on a removed provider is shown as retired, and a running team can switch it to another model.
  const leaderRetired = team.leaderKind === 'thread' && isRetiredModel(currentLeader)
  const switchable = !team.retiredEco && team.leaderKind !== 'codex' && Boolean(currentLeader)
  const nextLeader = leaderChoice ?? { model: currentLeader ?? '', effort: currentEffort }
  const leaderChanged = switchable && (nextLeader.model !== currentLeader || nextLeader.effort !== currentEffort)
  const leaderToClaude = leaderChanged && nextLeader.model.startsWith('claude:')
  const needsAuth = needsClaudeAuth(draft, team, server.settings.customModels) || leaderToClaude
  const showAuth = needsAuth || team.children.some((child) => child.kind === 'agent' && child.state !== 'removed')
  const teamTarget = team.sharedFallbackPolicy && Array.isArray(team.usageFallbackRoutes) && !team.leaderFallbackUsed ? usageFallbackChoice(team.usageFallbackRoutes, currentLeader) : null
  const teamFallback = teamTarget?.model ?? (team.sharedFallbackPolicy && Array.isArray(team.usageFallbackRoutes) && !team.leaderFallbackUsed ? '' : draft.leaderFallback ?? '')
  const teamFallbackEffort = teamTarget?.effort ?? (team.sharedFallbackPolicy && Array.isArray(team.usageFallbackRoutes) && !team.leaderFallbackUsed ? '' : draft.fallbackEffort ?? '')
  // Removed settings the team cannot run with are cleared before saving, so the leader does not switch while the rest is refused.
  const retiredBlock = retiredChildBlock(draft)
  // The server refuses a PTC change while the team's tasks work.
  const toolModeBlocked = Boolean(team.toolModeBusy) && draft.toolMode !== team.config?.toolMode
  const save = async () => {
    if (toolModeBlocked || retiredBlock || (needsAuth && !auth.ready)) return
    setSaving(true)
    const confirmation = showAuth && auth.ready ? auth.confirmation : undefined
    // A confirmation authorizes one action: the leader's Claude Code launch takes it when there is one.
    if (leaderChanged && !(await act('team.changeLeader', { teamId: team.id, model: nextLeader.model, effort: nextLeader.effort, authConfirmation: leaderToClaude ? confirmation : undefined }))) {
      setSaving(false)
      if (showAuth) { setAuth({ ready: false }); setAuthRevision((value) => value + 1) }
      return
    }
    const result = await act('team.update', { teamId: team.id, authConfirmation: leaderToClaude ? undefined : confirmation, patch: { models: draft.models, maxChildren: draft.maxChildren, toolMode: draft.toolMode, retiredProviders: draft.retiredProviders } })
    setSaving(false)
    if (result) onClose()
    else if (showAuth) { setAuth({ ready: false }); setAuthRevision((value) => value + 1) }
  }
  const leaderModel = team.leaderKind === 'thread' ? parseModel(server.threads.find((entry) => entry.id === team.leaderId)?.model) : null
  const leader = team.leaderKind === 'terminal' ? 'Claude Code' : leaderRetired && leaderModel ? retiredLabel(leaderModel.provider) : leaderModel ? server.catalog.providers[leaderModel.provider] ?? leaderModel.provider : PROVIDER_NAME[draft.leaderProvider]
  return (
    <Modal title="このチームの設定" onClose={onClose} width={620} className="team-start-modal">
      <div className="team-start-body">
        {switchable && <TeamLeaderField server={server} value={nextLeader.model} effort={nextLeader.effort} disabled={saving}
          onChange={(model, effort) => setLeaderChoice({ model, effort })} />}
        {leaderChanged && leaderRuntime(nextLeader.model) !== team.leaderKind && <p className="team-warning">実行方式が変わるため、会話は抜粋で引き継ぎます。リーダーが待機中のときだけ切り替えられます。</p>}
        <p className="muted">
          {!switchable && `リーダー（${leader}）はこのままです。`}子のモデルと数の変更は、次に起動する子から反映し、リーダーにも伝えます。動いている子はそのモデルのまま続けます。
        </p>
        <section className="account-card">
          <ChildCount config={draft} onChange={change} />
          <PtcToggle mode={draft.toolMode} disabled={saving || team.toolModeBusy} unavailable={ptcUnavailable(server)} onChange={(toolMode) => change({ toolMode })} />
          <div className="setting compact">
            <div>
              <h3>パーソナライズ</h3>
              <p className="muted">開始時に固定</p>
            </div>
            <span className="muted">{PERSONALIZE_OPTIONS.find((option) => option.value === (draft.personalizeMode ?? 'all'))?.label ?? 'すべて'}</span>
          </div>
        </section>
        <RetiredOn config={draft} onChange={change} />
        <ChildModels server={server} config={draft} onChange={change} />
        {team.leaderKind === 'codex' ? <p className="muted">Codexリーダーのフォールバックには対応していません。</p>
          : <FallbackSummary server={server} value={teamFallback} effort={teamFallbackEffort} shared={Boolean(team.sharedFallbackPolicy)}
            sourceSelected={Boolean(currentLeader)} disabled={saving} frozen />}
        {team.leaderFallbackUsed && <p className="muted">このチームではフォールバックを使用済みです。</p>}
        {!draft.models?.length && <p className="team-warning">子に使うモデルを少なくとも一つ選んでください。</p>}
        {showAuth && <ClaudeAuthConsent key={authRevision} workspace={team.workspace} teamId={team.id} onChange={setAuth} />}
      </div>
      <div className="modal-actions">
        <button type="button" className="button" onClick={onClose}>キャンセル</button>
        <button type="button" className="button primary" disabled={saving || toolModeBlocked || retiredBlock || !draft.models?.length || (needsAuth && !auth.ready)} onClick={() => void save()}>保存</button>
      </div>
    </Modal>
  )
}

/** 設定 → エージェントチーム: what a team is, and the settings seldom changed. */
export function TeamSettings() {
  const server = useStore((state) => state.server)
  if (!server) return null
  const saved = server.settings.agentTeams
  if (!saved) return <div className="settings-section"><p className="muted">Agent Planet を起動し直すと使えます。</p></div>
  const config = fullConfig(saved)
  const save = (patch: TeamSettingsPatch) => void act('settings.update', { patch: { agentTeams: patch } })
  const apiSubagent = usesClaudeApi(server.settings)
  return (
    <div className="settings-section">
      <ModeSection mark="TM" name="エージェントチーム">
        <p className="muted">
          サイドバーの <span className="cl-mark tm-mark inline">TM</span> で始め、構成もそこで選びます。
        </p>
        <RetiredOn config={config} onChange={save} />
        <BypassSwitch config={config} onChange={save} />
        <Switch title="報告をまとめて渡す" note="近い時間に届いた報告を1ターンにまとめます。"
          checked={config.batchReports !== false} onChange={(value) => save({ batchReports: value })} />
        <LeanChildrenSwitch config={config} onChange={save} />
        <TeamHarness mode="tm" />
      </ModeSection>
      {apiSubagent && (
        <p className="team-warning">
          サブエージェントに Claude（API の従量課金）が選ばれています。
          <button type="button" className="link-button" onClick={() => setState({ settingsOpen: 'models' })}>モデルの設定を開く</button>
        </p>
      )}
    </div>
  )
}
