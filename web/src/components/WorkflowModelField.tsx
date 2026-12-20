import { ChevronDown } from 'lucide-react'
import type { ReactNode } from 'react'
import type { AppState } from '../types'
import { AGY_PREFIX, CLAUDE_CODE_ALIASES, agyModels, claudeCodeModels, isProviderVisible, providerReady, visibleModels } from '../model-selection'
import { commandCodeEmptyHint, commandCodeStatus } from '../command-code-status'
import { effortLabel, parseModel } from '../util'
import { byNewest, refreshLocalModels, providerHeading, PROVIDER_NOTE, PROVIDER_ORDER } from './Pickers'
import { Dropdown, MenuDivider, MenuHeading, MenuItem } from './Popover'
import { useWheelSelect } from './useWheelSelect'

export const CLAUDE_CODE = CLAUDE_CODE_ALIASES

/** `levels`: a model whose reasoning levels are separate model values (AGY's); the field shows it as one model. */
interface ModelEntry { value: string; name: string; levels?: { effort: string; value: string }[] }
export interface ModelGroup { id: string; heading: string; note: string; models: ModelEntry[]; empty?: string; status?: string }

/** Whether an entry is the given value, at any of its levels. */
export function holds(entry: Pick<ModelEntry, 'value' | 'levels'>, value: string | null | undefined) {
  return entry.value === value || Boolean(entry.levels?.some((level) => level.value === value))
}

export function groupsHold(groups: ModelGroup[], value: string | null | undefined) {
  return groups.some((group) => group.models.some((entry) => holds(entry, value)))
}

/** The models a field offers, grouped and named as in the composer's model menu. Antigravity is
 * offered only where it runs as its own harness (a worker, a subagent, a team's child or leader),
 * never as a model of this app's own tasks. */
export function modelGroups(server: AppState, allowCodex = false, allowAgy = false): ModelGroup[] {
  const byProvider = new Map<string, { value: string; name: string; id: string }[]>()
  for (const model of visibleModels(server)) {
    if ((!allowCodex && model.provider === 'codex') || model.retired || !providerReady(server, model.provider)) continue
    byProvider.set(model.provider, [...(byProvider.get(model.provider) ?? []), model])
  }
  const order = [...new Set([...PROVIDER_ORDER, ...byProvider.keys()])].filter((provider) => byProvider.has(provider))
  const hasCommand = byProvider.has('command-code') || byProvider.has('command-code-claude')
  const command = commandCodeStatus(Boolean(server.accounts.commandCode?.configured), server.settings.modelAutoUpdate !== false, server.modelUpdate?.commandCode)
  const commandNotice = ['checking', 'pending', 'error', 'apply-error'].includes(command.kind) ? command.label : undefined
  const placeholder: ModelGroup[] = hasCommand || !isProviderVisible(server, 'command-code') ? [] : [{
    id: 'command-code', heading: 'Command Code', note: PROVIDER_NOTE['command-code'], models: [],
    empty: commandCodeEmptyHint(Boolean(server.accounts.commandCode?.configured), server.settings.modelAutoUpdate !== false, server.modelUpdate?.commandCode),
  }]
  return [
    { id: 'claude-code', heading: 'Claude Code', note: '', models: claudeCodeModels(server) },
    ...order.map((provider) => ({
      id: provider, heading: providerHeading(server, provider), note: PROVIDER_NOTE[provider] ?? '',
      models: byProvider.get(provider)!.sort(byNewest),
      ...(['command-code', 'command-code-claude'].includes(provider) && commandNotice ? { status: commandNotice } : {}),
    })),
    ...placeholder,
    ...(allowAgy && server.agyStatus !== 'missing' ? [{ id: 'agy', heading: 'Antigravity', note: '', models: agyModels(server),
      ...(server.agyStatus === 'loading' ? { empty: '読み込み中…' } : server.agyStatus === 'failed' ? { empty: 'モデル一覧を取得できません' } : {}) }] : []),
  ].filter((group) => group.models.length || ('empty' in group && group.empty))
}

/** The model name alone: the provider prefix truncated it in narrow pickers, and the menu already groups by provider. */
function selectedName(groups: ModelGroup[], value: string | null, currentName?: string) {
  return groups.flatMap((group) => group.models).find((entry) => holds(entry, value))?.name ?? currentName ?? 'モデルを選択'
}

/** Provider and model, for the tooltip and screen readers where the same name can exist on several routes. */
function routeName(groups: ModelGroup[], value: string | null, currentName?: string) {
  const name = groups.flatMap((group) => group.models).find((entry) => holds(entry, value))?.name ?? currentName
  if (!name) return 'モデルを選択'
  if (value?.startsWith('claude:')) return name === 'Claude Code の既定' ? name : `Claude Code / ${name}`
  if (value?.startsWith(AGY_PREFIX)) return `Antigravity / ${name}`
  if (parseModel(value)?.provider === 'anthropic') return `Claude（API） / ${name}`
  if (['command-code', 'command-code-claude'].includes(parseModel(value)?.provider ?? '')) return `Command Code / ${name}`
  return name
}

export function ModelField(props: {
  label: string; labelAction?: ReactNode; value: string; groups: ModelGroup[]; currentName?: string; disabled: boolean; onChange: (value: string) => void
  effort: string; efforts: string[]; effortsKnown?: boolean; onEffort: (value: string) => void; allowClearUnavailableEffort?: boolean; allowDefaultEffort?: boolean; unavailableEfforts?: string[]
  /** false: the wheel scrolls the page instead of stepping the model or level (fields stacked in a scrolling list). */
  wheel?: boolean
}) {
  const { label, labelAction, value, groups, currentName, disabled, onChange, wheel = true } = props
  const entries = groups.flatMap((group) => group.models)
  const current = entries.find((entry) => holds(entry, value))
  // A model whose levels are model values of their own: its level picks the value, never a separate effort.
  const levels = current?.levels?.length ? current.levels : null
  const level = levels?.find((entry) => entry.value === value) ?? null
  const { effort, efforts, effortsKnown = true, onEffort, allowClearUnavailableEffort = false, allowDefaultEffort = false, unavailableEfforts = [] } = levels
    ? {
        effort: level?.effort ?? '',
        efforts: levels.map((entry) => entry.effort),
        unavailableEfforts: props.unavailableEfforts,
        onEffort: (next: string) => { const chosen = levels.find((entry) => entry.effort === next); if (chosen && chosen.value !== value) onChange(chosen.value) },
      }
    : props
  const pick = (entry: ModelEntry | undefined) => {
    if (!entry) return
    const keep = level?.effort ?? effort
    onChange(entry.levels?.find((candidate) => candidate.effort === keep)?.value ?? entry.value)
  }
  const clearUnavailableEffort = allowClearUnavailableEffort && !efforts.length && Boolean(effort)
  const effortChoices = (clearUnavailableEffort ? [''] : allowDefaultEffort && efforts.length ? ['', ...efforts] : efforts)
    .filter((level) => !unavailableEfforts.includes(level))
  const effortName = !effortsKnown ? effort ? `${effortLabel(effort)}（未確認）` : '未確認' : clearUnavailableEffort ? `${effortLabel(effort)}（非対応）` : !efforts.length ? '指定不可' : effort ? `${effortLabel(effort)}${efforts.includes(effort) ? '' : '（非対応）'}` : allowDefaultEffort ? '既定' : '中'
  const name = routeName(groups, value, currentName)
  const modelWheel = useWheelSelect<HTMLButtonElement>(disabled || !wheel ? [] : entries.map((model) => model.value), current?.value ?? value, (next) => pick(entries.find((entry) => entry.value === next)))
  const effortWheel = useWheelSelect<HTMLButtonElement>(disabled || !wheel || !value ? [] : effortChoices, effortChoices.includes(effort) ? effort : null, onEffort)
  const shown = modelWheel.shown ?? value
  const wheelName = selectedName(groups, shown, shown === value ? currentName : undefined)
  const shownEffort = effortWheel.pending && effortWheel.shown ? effortLabel(effortWheel.shown) : effortName
  return <div className="ab-field">
    <span>{labelAction ? <>{label}{labelAction}</> : label}</span>
    <div className="ab-model-controls"><Dropdown
      placement="bottom"
      portal
      width={300}
      trigger={({ toggle, open }) => (
        <button ref={modelWheel.ref} type="button" className={`ab-picker ${open ? 'active' : ''} ${modelWheel.pending ? 'wheeling' : ''}`} aria-label={`${label}: ${name}`} title={name} aria-haspopup="menu" aria-expanded={open} disabled={disabled} onClick={() => { if (!open) refreshLocalModels(); toggle() }}>
          <span>{wheelName}</span>
          <ChevronDown size={13} />
        </button>
      )}
    >
      {(close) => (
        <div className="menu-scroll">
          {groups.map((group, index) => (
            <div key={group.id}>
              {index > 0 && <MenuDivider />}
              <MenuHeading>{group.heading}<span className="menu-heading-note">{group.note}</span></MenuHeading>
              {group.status && <MenuItem label={group.status} disabled onSelect={() => {}} />}
              {group.empty && <MenuItem label={group.empty} disabled onSelect={() => {}} />}
              {group.models.map((model) => (
                <MenuItem key={model.value} label={model.name} selected={holds(model, value)} onSelect={() => { if (!holds(model, value)) pick(model); close() }} />
              ))}
            </div>
          ))}
        </div>
      )}
    </Dropdown>
    <Dropdown portal width={160} className="ab-effort-menu" trigger={({ toggle, open }) => (
      <button ref={effortWheel.ref} type="button" className={`ab-effort ${effortWheel.pending ? 'wheeling' : ''}`} aria-label={`${label}の推論レベル: ${effortName}`} aria-haspopup="menu" aria-expanded={open} disabled={disabled || !value || !effortChoices.length} onClick={toggle}>
        <span>{shownEffort}</span><ChevronDown size={12} />
      </button>
    )}>
      {(close) => <>
        {(clearUnavailableEffort || (allowDefaultEffort && efforts.length > 0)) && !unavailableEfforts.includes('') && <MenuItem key="none" label={allowDefaultEffort ? '既定' : '指定なし'} selected={!effort} onSelect={() => { onEffort(''); close() }} />}
        {efforts.filter((value) => !unavailableEfforts.includes(value)).map((value) => <MenuItem key={value} label={effortLabel(value)} selected={effort === value} onSelect={() => { onEffort(value); close() }} />)}
      </>}
    </Dropdown></div>
  </div>
}
