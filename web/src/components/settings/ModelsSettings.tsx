import { useState } from 'react'
import { ChevronDown, ChevronUp, Plus, X } from 'lucide-react'
import { act, useStore } from '../../store'
import type { AppState, CatalogModel, Settings } from '../../types'
import { byNewest, providerHeading, PROVIDER_ORDER } from '../Pickers'
import { agyModels, agyVisibilityModels, isModelVisible, isProviderFiltered, isProviderVisible, isRetiredModel, knownAgyModel, modelDisplayName, retiredModelName } from '../../model-selection'
import { workflowLevels, workflowOptions } from '../../../shared/workflow-effort.js'
import { DROP_TYPE, ROUTE_KINDS, routeTargets, routesOf, savedModelName, targetGroups, type RouteParent, type SubagentRoute } from '../../subagent-routes'
import { Dropdown, MenuHeading, MenuItem } from '../Popover'
import { CLAUDE_CODE, ModelField, groupsHold, modelGroups } from '../WorkflowModelField'
import { TaskPresetModels } from '../TaskPresets'

type VisibilityModel = Pick<CatalogModel, 'value' | 'id' | 'name' | 'retired'>

function contextLabel(tokens: number) {
  if (tokens === 1_000_000) return '1M'
  return tokens % 1000 === 0 ? `${tokens / 1000}K` : tokens.toLocaleString()
}

function contextLimit(model: CatalogModel, limits: Settings['contextLimits']) {
  const { provider, value, maxContextWindow } = model
  const inherited = provider === 'openai-codex' || provider === 'anthropic' ? limits[provider] : null
  const choice = limits.models?.[value]
  const requested = choice === undefined ? inherited : choice
  return requested == null || !maxContextWindow ? null : Math.min(requested, maxContextWindow)
}

function ContextSize() {
  const server = useStore((state) => state.server)
  const [targets, setTargets] = useState<(string | null)[] | null>(null)
  if (!server) return null
  const { catalog, settings, accounts } = server
  const models = catalog.models.filter((model) => model.contextWindow && model.maxContextWindow && isProviderVisible(server, model.provider) &&
    (model.provider !== 'anthropic' || accounts.claude.configured))
  const available = new Map(models.map((model) => [model.value, model]))
  // Keep draft rows in order. Also include saved overrides, not every model inheriting a provider limit.
  const rows = targets?.filter((value) => value === null || available.has(value)) ?? []
  for (const [value, limit] of Object.entries(settings.contextLimits.models ?? {})) {
    if (limit != null && available.has(value) && !rows.includes(value)) rows.push(value)
  }
  if (!rows.length) rows.push(!targets && settings.defaultModel && available.has(settings.defaultModel) ? settings.defaultModel : null)
  const used = new Set(rows)
  return (
    <section className="account-card context-size">
      <div className="account-head">
        <h3>コンテキストサイズを下げる</h3>
        <button type="button" className="icon-button small" aria-label="コンテキストサイズのモデルを追加" title="モデルを追加"
          disabled={rows.length >= models.length} onClick={() => setTargets([...rows, null])}><Plus size={18} /></button>
      </div>
      {rows.map((target, index) => (
        <ContextSizeRow key={target ?? `empty-${index}`} server={server} model={target ? available.get(target) : undefined}
          models={models.filter((entry) => entry.value === target || !used.has(entry.value))}
          onPick={(value) => setTargets(rows.map((entry, i) => i === index ? value : entry))}
          onRemove={() => setTargets(rows.filter((_, i) => i !== index))}
          removable={rows.length > 1 || target !== null} />
      ))}
    </section>
  )
}

function ContextSizeRow({ server, model, models, onPick, onRemove, removable }: {
  server: AppState
  model?: CatalogModel
  models: CatalogModel[]
  onPick: (value: string) => void
  onRemove: () => void
  removable: boolean
}) {
  const { catalog, settings } = server
  const save = (size: number | null) => model && void act('settings.update', {
    patch: { contextLimits: { models: { [model.value]: size } } },
  })
  const name = model ? `${providerHeading(server, model.provider)} / ${model.name}` : 'モデルを選択'
  const selected = model && contextLimit(model, settings.contextLimits)
  const max = model?.maxContextWindow ?? 0
  // Keep small presets available on short windows and when a local model's allocation changes.
  const sizes = (catalog.contextOptions ?? []).filter((size) => size <= max && (
    size >= 64_000 || max <= 65_536 || size === selected
  )).reverse()
  return (
    <div className="ab-model-controls">
      <Dropdown portal placement="bottom" width={310} trigger={({ toggle, open }) => (
        <button type="button" className={`ab-picker${open ? ' active' : ''}`} onClick={toggle}
          aria-label={`コンテキストサイズのモデル: ${name}`} title={name} aria-haspopup="menu" aria-expanded={open} disabled={!models.length}>
          <span>{name}</span><ChevronDown size={13} />
        </button>
      )}>
        {(close) => <div className="menu-scroll">
          {PROVIDER_ORDER.map((provider) => {
            const entries = models.filter((entry) => entry.provider === provider).sort(byNewest)
            if (!entries.length) return null
            return <div key={provider}>
              <MenuHeading>{providerHeading(server, provider)}</MenuHeading>
              {entries.map((entry) => {
                const limit = contextLimit(entry, settings.contextLimits)
                return <MenuItem key={entry.value} label={entry.name} selected={entry.value === model?.value}
                  hint={limit == null ? undefined : contextLabel(limit)}
                  onSelect={() => { onPick(entry.value); close() }} />
              })}
            </div>
          })}
        </div>}
      </Dropdown>
      <select
        data-no-wheel
        aria-label={`${name} のコンテキストサイズ`}
        value={selected ?? ''}
        disabled={!model || (!sizes.length && selected == null)}
        onChange={(event) => save(event.target.value ? Number(event.target.value) : null)}
      >
        <option value="">{model?.contextWindow ? `既定（${contextLabel(model.contextWindow)}）` : 'サイズ'}</option>
        {selected != null && !sizes.includes(selected) && (
          <option value={selected} disabled>{contextLabel(selected)}（上限）</option>
        )}
        {sizes.map((size) => <option key={size} value={size}>{contextLabel(size)}</option>)}
      </select>
      {removable && <button type="button" className="icon-button small" aria-label={`${name} の設定を削除`} title="行を削除して既定に戻す"
        onClick={() => { if (selected != null) save(null); onRemove() }}><X size={15} /></button>}
    </div>
  )
}

/**
 * Where each kind of task sends its subagents. The chip names the kind that runs
 * them: pick another from its menu, or drag it onto another row. The pickers
 * choose that kind's model and reasoning level.
 */
function Subagents() {
  const server = useStore((state) => state.server)
  const [over, setOver] = useState<RouteParent | null>(null)
  if (!server) return null
  const enabled = server.settings.subagentsEnabled ?? true
  const routes = routesOf(server.settings)
  const groups = modelGroups(server, true, true)
  const save = (parent: RouteParent, change: Partial<SubagentRoute>) => void act('settings.update', { patch: { subagentRoutes: { [parent]: change } } })
  // Antigravity has no model of the task's own to fall back on, so it is chosen with one.
  const retarget = (parent: RouteParent, target: SubagentRoute['target']) => {
    const first = target === 'agy' ? agyModels(server)[0] : undefined
    save(parent, first ? { target, model: first.value, effort: null } : { target })
  }
  return (
    <section className="account-card">
      <div className="account-head">
        <div>
          <h3>サブエージェント</h3>
        </div>
        <label className="switch">
          <input
            type="checkbox"
            checked={enabled}
            onChange={(event) => void act('settings.update', { patch: { subagentsEnabled: event.target.checked } })}
            aria-label="サブエージェントを使う"
          />
          <span />
        </label>
      </div>
      {enabled && <div className="subagent-routes">{ROUTE_KINDS.map(({ id: parent, name }) => {
        const route = routes[parent]
        const targets = routeTargets(server, route.target)
        const target = targets.find((kind) => kind.id === route.target)!
        const model = route.model ?? ''
        const levels = model ? workflowLevels(server.catalog, model) : []
        const listed = targetGroups(groups, route.target)
        const filtered = isProviderFiltered(server, model)
        const choices = [
          ...(route.target === parent ? [{ id: 'same', heading: '', note: '', models: [{ value: '', name: '指定なし' }] }] : []),
          ...listed,
          // A saved model whose account is not connected stays visible instead of looking unset.
          ...(model && !filtered && !groupsHold(listed, model) && !knownAgyModel(server, model)
            ? [{ id: 'saved', heading: '', note: '', models: [{ value: model, name: isRetiredModel(model) ? retiredModelName(model) : `${savedModelName(model)}（利用不可）` }] }] : []),
        ]
        return (
          <div
            key={parent}
            className={`subagent-route${over === parent ? ' drop' : ''}`}
            onDragOver={(event) => {
              if (!Array.from(event.dataTransfer.types).includes(DROP_TYPE)) return
              event.preventDefault()
              setOver(parent)
            }}
            onDragLeave={(event) => { if (!event.currentTarget.contains(event.relatedTarget as Node | null)) setOver(null) }}
            onDrop={(event) => {
              event.preventDefault()
              setOver(null)
              const kind = targets.find((entry) => entry.id === event.dataTransfer.getData(DROP_TYPE))
              if (kind && kind.id !== route.target) retarget(parent, kind.id)
            }}
          >
            <ModelField
              wheel={false}
              label={name}
              labelAction={
                <Dropdown portal placement="bottom" width={160} trigger={({ toggle, open }) => (
                  <button
                    type="button"
                    className="route-chip"
                    draggable
                    aria-haspopup="menu"
                    aria-expanded={open}
                    aria-label={`${name}のサブエージェントの種類: ${target.name}`}
                    onClick={toggle}
                    onDragStart={(event) => {
                      event.dataTransfer.setData(DROP_TYPE, route.target)
                      event.dataTransfer.effectAllowed = 'copy'
                    }}
                  >
                    → {target.name}
                  </button>
                )}>
                  {(close) => targets.map((kind) => (
                    <MenuItem key={kind.id} label={kind.name} selected={kind.id === route.target} onSelect={() => { if (kind.id !== route.target) retarget(parent, kind.id); close() }} />
                  ))}
                </Dropdown>
              }
              value={model}
              groups={choices}
              currentName={filtered ? modelDisplayName(server, model) ?? savedModelName(model) : knownAgyModel(server, model)?.name}
              disabled={false}
              effort={route.effort ?? ''}
              efforts={workflowOptions(route.effort ?? '', levels)}
              allowDefaultEffort
              onChange={(value) => {
                const next = value ? workflowLevels(server.catalog, value) : []
                save(parent, { model: value || null, effort: route.effort && next?.includes(route.effort) ? route.effort : null })
              }}
              onEffort={(value) => save(parent, { effort: value || null })}
            />
          </div>
        )
      })}</div>}
      {enabled && ROUTE_KINDS.some(({ id }) => isRetiredModel(routes[id].model)) && (
        <p className="team-warning">OpenScale は廃止されました。該当の委託は、モデルを選び直すまで止まります。</p>
      )}
    </section>
  )
}

const PROVIDER_FILTERS = PROVIDER_ORDER.filter((id) => id !== 'command-code-claude')
const API_LABELS: Record<string, string> = { openai: 'OpenAI API', anthropic: 'Claude API', deepseek: 'DeepSeek API' }

function ProviderVisibility({ server }: { server: AppState }) {
  const count = PROVIDER_FILTERS.filter((id) => isProviderVisible(server, id)).length
  return (
    <details className="provider-visibility">
      <summary className="account-head">
        <h3>表示するプロバイダー</h3>
        <span className="model-visibility-action">{count} / {PROVIDER_FILTERS.length}<ChevronDown size={14} /></span>
      </summary>
      <div className="model-visibility-grid">
        {PROVIDER_FILTERS.map((id) => (
          <label key={id} className="model-visibility-row">
            <input type="checkbox" checked={isProviderVisible(server, id)}
              onChange={(event) => void act('settings.update', { patch: { providerVisibility: { [id]: event.target.checked } } })} />
            <span>{API_LABELS[id] ?? providerHeading(server, id)}</span>
          </label>
        ))}
      </div>
    </details>
  )
}

function ModelVisibility() {
  const server = useStore((state) => state.server)
  const [open, setOpen] = useState(false)
  if (!server) return null
  const groups = new Map<string, VisibilityModel[]>()
  const aliases = CLAUDE_CODE.map((model) => ({ ...model, id: model.value.slice(7) }))
  const codeModels = server.catalog.models.filter((model) => model.provider === 'anthropic' && !aliases.some((alias) => alias.id === model.id))
    .map(({ id, name, retired }) => ({ id, name, retired, value: `claude:${id}` }))
  groups.set('claude-code', [...aliases, ...codeModels])
  for (const model of server.catalog.models) {
    if (!isProviderVisible(server, model.provider)) continue
    if (model.provider === 'anthropic' && !server.accounts.claude.configured) continue
    const list = groups.get(model.provider) ?? []
    list.push(model)
    groups.set(model.provider, list)
  }
  const agy = agyVisibilityModels(server)
  if (agy.length) groups.set('agy', agy)
  const providers = [...new Set([...Object.keys(server.catalog.providers), ...groups.keys()])]
    .filter((provider) => groups.has(provider))
  const isVisible = (model: { value: string; retired?: boolean }) => isModelVisible(server, model)
  const all = [...groups.values()].flat()
  const hidden = all.filter((model) => !isVisible(model))
  const total = all.length
  const set = (models: { value: string; retired?: boolean }[], visible: boolean) => {
    const modelVisibility = Object.fromEntries(models.filter((model) => isVisible(model) !== visible).map((model) => [model.value, visible]))
    if (Object.keys(modelVisibility).length) void act('settings.update', { patch: { modelVisibility } })
  }
  return (
    <section className="account-card">
      <ProviderVisibility server={server} />
      <button type="button" className="model-visibility-toggle" aria-expanded={open} onClick={() => setOpen(!open)}>
        <span>
          <h3>モデルピッカーに表示するモデル</h3>
          <span className="muted">
            {total === 0
              ? 'モデル一覧を読み込み中です…'
              : hidden.length === 0
                ? `すべて表示中（${total}）`
                : `${total - hidden.length} / ${total} を表示中 · 非表示: ${hidden.slice(0, 3).map((model) => model.name).join('、')}${hidden.length > 3 ? ` ほか ${hidden.length - 3}` : ''}`}
          </span>
        </span>
        <span className="model-visibility-action">{open ? '閉じる' : '変更する'}{open ? <ChevronUp size={14} /> : <ChevronDown size={14} />}</span>
      </button>
      {open && (
        <>
          {providers.map((provider) => {
            const models = [...groups.get(provider)!].sort(byNewest)
            const name = provider === 'claude-code' ? 'Claude Code' : provider === 'anthropic' ? 'Claude（API）' : provider === 'agy' ? 'Antigravity' : server.catalog.providers[provider] ?? provider
            return (
              <div key={provider} className="model-visibility">
                <div className="model-visibility-head">
                  <span>{name}</span>
                  <span>
                    <button type="button" className="link-button" onClick={() => set(models, true)}>すべて表示</button>
                    <button type="button" className="link-button" onClick={() => set(models, false)}>すべて隠す</button>
                  </span>
                </div>
                <div className="model-visibility-grid">
                  {models.map((model) => {
                    const visible = isVisible(model)
                    return (
                      <label key={model.value} className={`model-visibility-row${visible ? '' : ' off'}`} title={model.id}>
                        <input
                          type="checkbox"
                          checked={visible}
                          onChange={(event) => set([model], event.target.checked)}
                          aria-label={`${['claude-code', 'anthropic', 'agy'].includes(provider) ? name + ' ' : ''}${model.name} をモデルピッカーに表示`}
                        />
                        <span>{model.name}{model.retired && <small className="muted"> · 提供終了の可能性</small>}</span>
                      </label>
                    )
                  })}
                </div>
              </div>
            )
          })}
        </>
      )}
    </section>
  )
}

export function ModelsSettings() {
  return (
    <div className="settings-section">
      <ModelVisibility />
      <ContextSize />
      <TaskPresetModels />
      <Subagents />
    </div>
  )
}
