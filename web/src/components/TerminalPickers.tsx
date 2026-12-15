import { useState } from 'react'
import { Brain, ChevronDown } from 'lucide-react'
import { act, useStore } from '../store'
import type { AppState, TerminalSummary } from '../types'
import { CUSTOM_PREFIX, UNUSABLE_CUSTOM_NAME, customModelOf, harnessCustoms, isModelVisible } from '../model-selection'
import { effortLabel, pickableEfforts } from '../util'
import { byNewest } from './Pickers'
import { Dropdown, MenuHeading, MenuItem } from './Popover'
import { useWheelSelect } from './useWheelSelect'

/** The levels `claude --effort` takes. */
const CLAUDE_EFFORTS = ['low', 'medium', 'high', 'xhigh', 'max']
/**
 * Claude Code's own aliases: they follow the newest model of each family.
 * Offered for a family the model list does not have, where they would only repeat a named model.
 */
const ALIASES = [
  { id: 'opus', name: 'Opus（最新）' },
  { id: 'sonnet', name: 'Sonnet（最新）' },
  { id: 'haiku', name: 'Haiku（最新）' },
]
const NOTE = '両方を選ぶか、外側を押すと反映します。待機中なら会話を引き継いで Claude Code を起動し直します。このタスクにだけ適用し、Claude Code の既定の設定は変わりません。'

const family = (id: string) => ALIASES.findIndex((alias) => id.includes(alias.id))

/** Claude models from the model list (Claude Code takes their ids, claude-opus-5-5), Opus first. */
export function claudeModels(server: AppState | null) {
  const listed = server ? server.catalog.models.filter((model) => model.provider === 'anthropic'
    && isModelVisible(server, { ...model, value: `claude:${model.id}` })) : []
  const rank = (id: string) => (family(id) < 0 ? ALIASES.length : family(id))
  listed.sort((a, b) => rank(a.id) - rank(b.id) || byNewest(a, b))
  const aliases = ALIASES.filter((alias) => (!server || isModelVisible(server, { value: `claude:${alias.id}` }))
    && !listed.some((model) => model.id.includes(alias.id)))
  return [...aliases, ...listed]
}

/** A model's name without the "Claude" every entry here shares. */
export function claudeModelName(server: AppState | null, id: string | null) {
  if (!id) return null
  const custom = customModelOf(server?.settings, id)
  if (custom) return custom.name
  if (id.startsWith(CUSTOM_PREFIX)) return UNUSABLE_CUSTOM_NAME
  const name = ALIASES.find((alias) => alias.id === id)?.name
    ?? server?.catalog.models.find((model) => model.provider === 'anthropic' && model.id === id)?.name
    ?? id
  return name.replace(/^Claude\s+/, '')
}

/** The levels a model has, as the model list knows them; else all of Claude Code's. */
export function claudeEfforts(server: AppState | null, chosen: string | null) {
  // A custom model takes the levels of its orchestrator.
  const model = customModelOf(server?.settings, chosen)?.orchestrator.replace(/^claude:/, '') ?? chosen
  const known = model ? server?.catalog.effortsByModel[JSON.stringify(['anthropic', model])] : undefined
  return known ? pickableEfforts(known).map((effort) => effort.value).filter((value) => CLAUDE_EFFORTS.includes(value)) : CLAUDE_EFFORTS
}

function configure(terminal: TerminalSummary, patch: { model?: string | null; effort?: string | null; custom?: string }) {
  void act('terminal.configure', { terminalId: terminal.id, ...patch })
}

/** What is being chosen in the open panel ('' is Claude Code's default), and which columns were touched. */
interface Draft {
  model: string
  effort: string
  picked: { model: boolean; effort: boolean }
}

export function TerminalModelPicker({ terminal }: { terminal: TerminalSummary }) {
  const server = useStore((state) => state.server)
  const customs = server && !terminal.team ? harnessCustoms(server, 'claude').filter((entry) => entry.ready) : []
  const busy = terminal.state !== 'running'
    ? null
    : terminal.activity !== 'idle'
      ? '作業中は変更できません'
      : terminal.background > 0 ? '裏で作業中は変更できません' : null
  return <ClaudeModelPicker model={terminal.custom ?? terminal.model} effort={terminal.effort} modelInUse={terminal.custom ? null : terminal.modelInUse} effortInUse={terminal.effortInUse}
    busy={busy} note={NOTE} customs={customs}
    onChange={({ model, ...patch }) => configure(terminal, model?.startsWith('custom:') ? { ...patch, custom: model } : { ...patch, ...(model === undefined ? null : { model }) })} />
}

/**
 * One chip for the model and the reasoning level of Claude Code: its panel lists
 * models on the left and levels on the right, and choosing one of each applies
 * both at once (for a terminal, in a single restart of it). The wheel over either
 * half of the chip steps that half on its own. `onChange` gets only what changed.
 */
export function ClaudeModelPicker({ model, effort, modelInUse = null, effortInUse = null, busy = null, note, portal, customs = [], onChange }: {
  model: string | null
  effort: string | null
  modelInUse?: string | null
  effortInUse?: string | null
  /** Why it cannot be changed now. */
  busy?: string | null
  note: string
  portal?: boolean
  /** Custom models Claude Code leads, chosen like a model. */
  customs?: { value: string; name: string; presetEffort?: string }[]
  onChange: (patch: { model?: string | null; effort?: string | null }) => void
}) {
  const server = useStore((state) => state.server)
  const [draft, setDraft] = useState<Draft | null>(null)
  const models = claudeModels(server)
  const efforts = claudeEfforts(server, model ?? modelInUse)
  const preset = (value: string | null) => customs.find((entry) => entry.value === value)?.presetEffort
  // Nothing to step through while Claude Code is working.
  const modelWheel = useWheelSelect<HTMLSpanElement>(busy ? [] : ['', ...customs.map((entry) => entry.value), ...models.map((entry) => entry.id)], model ?? '',
    (value) => {
      const level = preset(value)
      onChange({ model: value || null, ...(level ? { effort: level } : null) })
    })
  const effortWheel = useWheelSelect<HTMLSpanElement>(busy ? [] : ['', ...efforts], effort ?? '',
    (value) => onChange({ effort: value || null }))
  const shownModel = modelWheel.pending ? modelWheel.shown : model ?? modelInUse
  const preview = modelWheel.pending ? preset(shownModel) : undefined
  const shownEffort = effortWheel.pending ? effortWheel.shown : preview ?? effort ?? effortInUse

  const apply = () => {
    if (!draft) return
    setDraft(null)
    const chosen = { model: draft.model || null, effort: draft.effort || null }
    const patch = {
      ...(chosen.model !== model ? { model: chosen.model } : null),
      ...(chosen.effort !== effort || (chosen.model !== model && preset(chosen.model)) ? { effort: chosen.effort } : null),
    }
    if (Object.keys(patch).length) onChange(patch)
  }

  return (
    <Dropdown
      width={420}
      portal={portal}
      onClose={apply}
      trigger={({ toggle, open }) => (
        <button
          type="button"
          className={`chip terminal-picker ${open ? 'active' : ''} ${modelWheel.pending || effortWheel.pending ? 'wheeling' : ''}`}
          onClick={() => {
            if (!open) setDraft({ model: model ?? '', effort: effort ?? '', picked: { model: false, effort: false } })
            toggle()
          }}
          disabled={Boolean(busy)}
          title={busy ?? 'モデルと推論の深さ（ホイールでも切り替え）'}
        >
          <span ref={modelWheel.ref} className="terminal-picker-model">{claudeModelName(server, shownModel || null) ?? 'Claude Code の既定'}</span>
          <span ref={effortWheel.ref} className="terminal-picker-effort">
            <Brain size={13} />
            {shownEffort ? effortLabel(shownEffort) : '既定'}
          </span>
          <ChevronDown size={13} />
        </button>
      )}
    >
      {(close) => {
        if (!draft) return null
        const levels = claudeEfforts(server, draft.model || modelInUse)
        const pick = (next: Partial<Pick<Draft, 'model' | 'effort'>>, column: 'model' | 'effort') => {
          const updated = { ...draft, ...next, picked: { ...draft.picked, [column]: true } }
          if (column === 'model' && !draft.picked.effort) updated.effort = preset(updated.model) ?? updated.effort
          // A level the new model does not have falls back to Claude Code's default.
          if (column === 'model' && updated.effort && !claudeEfforts(server, updated.model || modelInUse).includes(updated.effort)) {
            updated.effort = ''
          }
          setDraft(updated)
          if (updated.picked.model && updated.picked.effort) close()
        }
        return (
          <>
            <div className="terminal-picker-columns">
              <div className="menu-scroll">
                {customs.length > 0 && <MenuHeading>カスタム</MenuHeading>}
                {customs.map((entry) => (
                  <MenuItem
                    key={entry.value}
                    label={entry.name}
                    selected={entry.value === draft.model}
                    onSelect={() => pick({ model: entry.value }, 'model')}
                  />
                ))}
                <MenuHeading>モデル</MenuHeading>
                <MenuItem
                  label="既定"
                  description={modelInUse && !model ? `今は ${claudeModelName(server, modelInUse)}` : 'Claude Code の設定'}
                  selected={!draft.model}
                  onSelect={() => pick({ model: '' }, 'model')}
                />
                {models.map((entry) => (
                  <MenuItem
                    key={entry.id}
                    label={claudeModelName(server, entry.id)}
                    selected={entry.id === draft.model}
                    onSelect={() => pick({ model: entry.id }, 'model')}
                  />
                ))}
              </div>
              <div className="menu-scroll">
                <MenuHeading>推論の深さ</MenuHeading>
                <MenuItem
                  label="既定"
                  description={effortInUse && !effort ? `今は ${effortLabel(effortInUse)}` : 'Claude Code の設定'}
                  selected={!draft.effort}
                  onSelect={() => pick({ effort: '' }, 'effort')}
                />
                {levels.map((level) => (
                  <MenuItem
                    key={level}
                    label={effortLabel(level)}
                    selected={level === draft.effort}
                    onSelect={() => pick({ effort: level }, 'effort')}
                  />
                ))}
              </div>
            </div>
            <div className="menu-footnote">{note}</div>
          </>
        )
      }}
    </Dropdown>
  )
}
