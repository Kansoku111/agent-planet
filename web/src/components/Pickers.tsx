import { useMemo } from 'react'
import {
  Brain, ChevronDown, FolderOpen, FolderPlus, KeyRound, Monitor, Shield, ShieldAlert, ShieldCheck, X,
} from 'lucide-react'
import { act, setState, useStore } from '../store'
import type { AppState, CatalogModel, PermissionMode } from '../types'
import { HARNESS_NAME, customModelReady, effortModel, harnessOf, modelDisplayName, providerReady, visibleModels, type Harness } from '../model-selection'
import { commandCodeStatus } from '../command-code-status'
export { pickDefaultModel, providerReady } from '../model-selection'
import { basename, effortLabel, nearestEffort, parseModel, PERMISSION_INFO, pickableEfforts, workspaceLabel } from '../util'
import { Dropdown, MenuDivider, MenuHeading, MenuItem } from './Popover'
import { openProjectDialog } from './ProjectDialog'
import { useWheelSelect } from './useWheelSelect'

export const PROVIDER_ORDER = ['openai-codex', 'openai', 'anthropic', 'deepseek', 'opencode-go', 'command-code', 'command-code-claude', 'local-llm']
export const providerHeading = (server: AppState, provider: string) => provider === 'anthropic' ? 'Claude（API）' : server.catalog.providers[provider] ?? provider
export const PROVIDER_NOTE: Record<string, string> = {
  'openai-codex': 'ChatGPT サブスクリプション',
  openai: 'OpenAI API キー（従量課金）',
  anthropic: 'Anthropic API キー',
  deepseek: 'DeepSeek API キー',
  'opencode-go': 'OpenCode Go サブスクリプション',
  'command-code': 'API・プラン対象を確認',
  'command-code-claude': 'API・プラン対象を確認',
  'local-llm': 'このネットワークのサーバー',
}

/** Version a model id carries (gpt-6.1-sol → [6, 1], claude-sonnet-5-5 → [5, 5]). */
function modelVersion(id: string): [number, number] {
  const match = /(?:^|[-v])(\d+)(?:[.-](\d+))?(?=-|$|[a-z])/i.exec(id.replace(/^[a-z]+-/i, '-'))
  return match ? [Number(match[1]), Number(match[2] ?? 0)] : [-1, 0]
}

/** Newest first, then alphabetical within one version. */
export function byNewest(a: { id: string }, b: { id: string }) {
  const [am, an] = modelVersion(a.id)
  const [bm, bn] = modelVersion(b.id)
  return bm - am || bn - an || a.id.localeCompare(b.id)
}

/**
 * `portal`: for a picker in a narrow panel, whose menu would otherwise leave the window.
 * `custom`: also offer the custom models (設定 → カスタムモデル), for a task's own turns.
 * `onHarness`: a new task's picker also offers those another harness leads, and opens its task.
 */
export function ModelPicker({ value, onChange, portal, custom = false, onHarness }: {
  value: string | null
  onChange: (value: string) => void
  portal?: boolean
  custom?: boolean
  onHarness?: (value: string, harness: Harness) => void
}) {
  const server = useStore((state) => state.server)
  // Regrouped only when the server state changes, not on every render of the composer.
  const { groups, order, selectable, customs } = useMemo(() => {
    const groups = new Map<string, CatalogModel[]>()
    for (const model of server ? visibleModels(server) : []) {
      if (model.provider === 'codex') continue
      const list = groups.get(model.provider) ?? []
      list.push(model)
      groups.set(model.provider, list)
    }
    // The provider must remain discoverable while its inventory is absent or still applying.
    if (!groups.has('command-code') && !groups.has('command-code-claude')) groups.set('command-code', [])
    // Models the ChatGPT account no longer offers sink to the bottom of their group.
    for (const list of groups.values()) list.sort((a, b) => Number(Boolean(a.retired)) - Number(Boolean(b.retired)) || byNewest(a, b))
    const order = [...new Set([...PROVIDER_ORDER, ...groups.keys()])].filter((provider) => groups.has(provider))
    // The wheel walks the models the menu offers, in menu order.
    const customs = server && custom
      ? (server.settings.customModels ?? [])
          .map((model) => ({ value: `custom:${model.id}`, name: model.name, ready: customModelReady(server, model), harness: harnessOf(model.orchestrator) }))
          .filter((model) => model.harness === 'app' || onHarness)
      : []
    const selectable = server
      ? [
          // The wheel never opens another task.
          ...customs.filter((model) => model.ready && model.harness === 'app').map((model) => model.value),
          ...order.filter((provider) => providerReady(server, provider)).flatMap((provider) => groups.get(provider)!.map((model) => model.value)),
        ]
      : []
    return { groups, order, selectable, customs }
  }, [server, custom, onHarness])
  const wheel = useWheelSelect<HTMLButtonElement>(selectable, value, onChange)
  if (!server) return null
  const label = modelDisplayName(server, wheel.shown) ?? 'モデルを選択'
  return (
    <Dropdown
      width={300}
      portal={portal}
      trigger={({ toggle, open }) => (
        <button
          ref={wheel.ref}
          type="button"
          className={`chip ${open ? 'active' : ''} ${wheel.pending ? 'wheeling' : ''}`}
          onClick={toggle}
          title="モデル（ホイールで切り替え）"
        >
          <span>{label}</span>
          <ChevronDown size={13} />
        </button>
      )}
    >
      {(close) => (
        <div className="menu-scroll">
          {order.length === 0 && !customs.length && <div className="menu-empty">{server.catalog.models.length ? '表示するモデルがありません。設定からチェックを入れてください。' : 'モデル一覧を読み込み中です…'}</div>}
          {customs.length > 0 && (
            <div>
              <MenuHeading>カスタム</MenuHeading>
              {customs.map((model) => (
                <MenuItem
                  key={model.value}
                  label={model.name}
                  description={!model.ready ? '未接続のモデルを含みます' : model.harness === 'app' ? undefined : `${HARNESS_NAME[model.harness]} で開きます`}
                  disabled={!model.ready}
                  selected={model.value === value}
                  onSelect={() => {
                    if (model.harness === 'app') onChange(model.value)
                    else onHarness?.(model.value, model.harness)
                    close()
                  }}
                />
              ))}
            </div>
          )}
          {order.map((provider, index) => {
            const ready = providerReady(server, provider)
            const command = ['command-code', 'command-code-claude'].includes(provider)
              ? commandCodeStatus(Boolean(server.accounts.commandCode?.configured), server.settings.modelAutoUpdate !== false, server.modelUpdate?.commandCode) : null
            const entries = groups.get(provider)!
            return (
              <div key={provider}>
                {(index > 0 || customs.length > 0) && <MenuDivider />}
                <MenuHeading>
                  {providerHeading(server, provider)}
                  <span className="menu-heading-note">{PROVIDER_NOTE[provider] ?? ''}</span>
                </MenuHeading>
                {ready && command && ['checking', 'pending', 'error', 'apply-error'].includes(command.kind) && (
                  <MenuItem label={command.label} description={command.kind === 'pending' ? '作業中は終了後に反映します' : undefined} disabled onSelect={() => {}} />
                )}
                {ready && command && !entries.length && !['checking', 'pending'].includes(command.kind) && (
                  <MenuItem icon={<KeyRound size={14} />} label={command.kind === 'ready' || command.kind === 'manual' || command.kind === 'partial' ? '表示するモデルを設定…' : 'Command Code の設定を開く…'}
                    onSelect={() => { close(); setState({ settingsOpen: command.kind === 'ready' || command.kind === 'manual' || command.kind === 'partial' ? 'models' : 'accounts' }) }} />
                )}
                {ready
                  ? entries.map((model) => (
                    <MenuItem
                      key={model.value}
                      label={model.name}
                      description={model.retired ? 'ChatGPT の一覧にありません（提供終了の可能性）' : undefined}
                      selected={model.value === value}
                      onSelect={() => {
                        onChange(model.value)
                        close()
                      }}
                    />
                  ))
                  : (
                    <MenuItem
                      icon={<KeyRound size={14} />}
                      label={provider === 'openai-codex' ? 'ChatGPT にサインイン…' : 'API キーを設定…'}
                      description="設定を開きます"
                      onSelect={() => {
                        close()
                        setState({ settingsOpen: 'accounts' })
                      }}
                    />
                  )}
              </div>
            )
          })}
          {(order.length > 0 || customs.length > 0) && <MenuDivider />}
          <MenuItem
            label="表示するモデルを設定…"
            onSelect={() => {
              close()
              setState({ settingsOpen: 'models' })
            }}
          />
        </div>
      )}
    </Dropdown>
  )
}

export function EffortPicker({ model: chosen, value, onChange, portal }: { model: string | null; value: string; onChange: (value: string) => void; portal?: boolean }) {
  const catalog = useStore((state) => state.server?.catalog)
  const settings = useStore((state) => state.server?.settings)
  const model = effortModel(settings, chosen)
  const provider = parseModel(model)?.provider
  const command = ['command-code', 'command-code-claude'].includes(provider ?? '')
  const available = !catalog ? [] : command && model ? catalog.effortsByModel[model] ?? [] : (model && catalog.effortsByModel[model]) || catalog.fallbackEfforts
  const efforts = pickableEfforts(available)
  const hasDefault = command && available.some((entry) => entry.value === '')
  const choices = hasDefault ? [{ value: '', name: '既定' }, ...efforts] : efforts
  const values = choices.map((effort) => effort.value)
  // A level this model lacks shows (and is sent) as the nearest one it has.
  const current = hasDefault && !value ? '' : nearestEffort(value, efforts.map((effort) => effort.value))
  const wheel = useWheelSelect<HTMLButtonElement>(values, current, onChange)
  if (!catalog || choices.length <= 1) return null
  return (
    <Dropdown
      width={200}
      portal={portal}
      trigger={({ toggle, open }) => (
        <button
          ref={wheel.ref}
          type="button"
          className={`chip ${open ? 'active' : ''} ${wheel.pending ? 'wheeling' : ''}`}
          onClick={toggle}
          title="推論の深さ（ホイールで切り替え）"
        >
          <Brain size={13} />
          <span>{hasDefault && wheel.shown === '' ? '既定' : effortLabel(wheel.shown ?? '')}</span>
          <ChevronDown size={13} />
        </button>
      )}
    >
      {(close) => (
        <>
          <MenuHeading>推論の深さ</MenuHeading>
          {choices.map((effort) => (
            <MenuItem
              key={effort.value}
              label={hasDefault && effort.value === '' ? '既定' : effortLabel(effort.value, effort.name)}
              selected={effort.value === current}
              onSelect={() => {
                onChange(effort.value)
                close()
              }}
            />
          ))}
        </>
      )}
    </Dropdown>
  )
}

const MODE_ICONS: Record<PermissionMode, typeof Shield> = {
  'read-only': Shield,
  'workspace-write': ShieldCheck,
  'danger-full-access': ShieldAlert,
}

export function PermissionPicker({ value, onChange, existing, disabled }: {
  value: PermissionMode
  onChange: (value: PermissionMode) => void
  existing?: boolean
  disabled?: boolean
}) {
  const modes = useStore((state) => state.server?.permissionModes) ?? ['read-only', 'workspace-write', 'danger-full-access']
  const Icon = MODE_ICONS[value]
  return (
    <Dropdown
      width={320}
      trigger={({ toggle, open }) => (
        <button
          type="button"
          className={`chip ${open ? 'active' : ''} ${value === 'danger-full-access' ? 'warn' : ''}`}
          onClick={toggle}
          disabled={disabled}
          title={disabled ? '作業中は変更できません' : '実行モード'}
        >
          <Icon size={13} />
          <span>{PERMISSION_INFO[value].label}</span>
          <ChevronDown size={13} />
        </button>
      )}
    >
      {(close) => (
        <>
          <MenuHeading>実行モード</MenuHeading>
          {modes.map((mode) => {
            const ModeIcon = MODE_ICONS[mode]
            return (
              <div key={mode}>
              <MenuItem
                icon={<ModeIcon size={15} />}
                label={PERMISSION_INFO[mode].label}
                description={PERMISSION_INFO[mode].description}
                selected={mode === value}
                danger={mode === 'danger-full-access'}
                onSelect={() => {
                  onChange(mode)
                  close()
                }}
              />
              </div>
            )
          })}
          {existing && <div className="menu-footnote">次の依頼から適用します。会話はそのまま引き継ぎます。</div>}
        </>
      )}
    </Dropdown>
  )
}

export function WorkspacePicker({ value, onChange, placement = 'bottom' }: {
  value: string | null
  onChange: (value: string) => void
  placement?: 'top' | 'bottom'
}) {
  const workspaces = useStore((state) => state.server?.settings.workspaces) ?? []
  const myPc = useStore((state) => state.server?.app.myPc) ?? ''
  const names = useStore((state) => state.server?.settings.projectNames)
  return (
    <Dropdown
      width={360}
      placement={placement}
      trigger={({ toggle, open }) => (
        <button type="button" className={`chip workspace-chip ${open ? 'active' : ''}`} onClick={toggle} title={value ?? 'ワークスペース'}>
          {value && value === myPc ? <Monitor size={14} /> : <FolderOpen size={14} />}
          <span>{value ? workspaceLabel(value, myPc, names) : 'ワークスペースを選択'}</span>
          <ChevronDown size={13} />
        </button>
      )}
    >
      {(close) => (
        <>
          {myPc && (
            <MenuItem
              icon={<Monitor size={14} />}
              label="My PC"
              description="プロジェクトなし（リポジトリを参照しない）"
              selected={value === myPc}
              onSelect={() => {
                onChange(myPc)
                close()
              }}
            />
          )}
          {workspaces.length > 0 && <MenuDivider />}
          {workspaces.length > 0 && <MenuHeading>プロジェクト</MenuHeading>}
          <div className="menu-scroll short">
            {workspaces.map((workspace) => (
              <div key={workspace} className="workspace-row">
                <MenuItem
                  icon={<FolderOpen size={14} />}
                  label={workspaceLabel(workspace, myPc, names)}
                  description={workspace}
                  selected={workspace === value}
                  onSelect={() => {
                    onChange(workspace)
                    close()
                  }}
                />
                <button
                  type="button"
                  className="icon-button small row-remove"
                  title="一覧から外す"
                  aria-label={`${basename(workspace)} を一覧から外す`}
                  onClick={() => void act('workspace.remove', { path: workspace })}
                >
                  <X size={13} />
                </button>
              </div>
            ))}
          </div>
          {workspaces.length > 0 && <MenuDivider />}
          <MenuItem
            icon={<FolderPlus size={14} />}
            label="プロジェクトを作成…"
            onSelect={() => {
              close()
              openProjectDialog()
            }}
          />
        </>
      )}
    </Dropdown>
  )
}
