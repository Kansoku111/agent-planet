import { useEffect, useState } from 'react'
import { Plus, Trash2 } from 'lucide-react'
import { act, request, useStore } from '../../store'
import type { AppState, CustomModel } from '../../types'
import { harnessOf, isProviderFiltered, modelDisplayName } from '../../model-selection'
import { pickableEfforts } from '../../util'
import type { AuthConsentState } from '../../team-auth-consent'
import { ClaudeAuthConsent } from '../ClaudeAuthConsent'
import { ModelField, groupsHold, modelGroups } from '../WorkflowModelField'
import { workflowLevels, workflowOptions } from '../../../shared/workflow-effort.js'

/** The server's limits (crates/ad-config/src/settings/mod.rs). */
const MODELS_MAX = 20
const NAME_MAX = 40
const CALLS_MAX = 30
const REVISIONS_MAX = CALLS_MAX - 1
const REVISIONS_DEFAULT = 3

const copy = (list: CustomModel[]) => list.map((model) => ({ ...model }))
const same = (a: CustomModel[], b: CustomModel[]) => JSON.stringify(a) === JSON.stringify(b)
/** Lower-case letters, digits and hyphens, as the server takes them; also outside a secure context. */
const newId = () => `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`

type Groups = ReturnType<typeof modelGroups>

/** Ordinary tasks only expose the levels in the composer's effort picker. */
function orchestratorLevels({ catalog }: AppState, { orchestrator, orchestratorEffort }: CustomModel) {
  if (!orchestrator) return []
  if (harnessOf(orchestrator) === 'app') {
    return pickableEfforts(catalog.effortsByModel[orchestrator] ?? catalog.fallbackEfforts).map(({ value }) => value)
  }
  return workflowOptions(orchestratorEffort, workflowLevels(catalog, orchestrator)) ?? []
}

/** The first reason the list cannot be saved, or null. */
function problemOf(models: CustomModel[], groups: Groups, server: AppState): string | null {
  const names = new Set<string>()
  for (const model of models) {
    const name = model.name.trim()
    if (!name) return '名前を入力してください'
    if (name.length > NAME_MAX) return `名前は${NAME_MAX}文字までです`
    if (names.has(name)) return `「${name}」が重複しています`
    names.add(name)
    // A hidden provider must not block saving unrelated edits to the list.
    const saved = server.settings.customModels?.find((entry) => entry.id === model.id)
    const kept = (role: 'orchestrator' | 'worker') => saved?.[role] === model[role] && isProviderFiltered(server, model[role])
    if (!groupsHold(groups, model.orchestrator) && !kept('orchestrator')) return `「${name}」の指揮役を選んでください`
    if (!groupsHold(groups, model.worker) && !kept('worker')) return `「${name}」の作業役を選んでください`
    if (!Number.isInteger(model.maxCalls) || model.maxCalls < 1 || model.maxCalls > CALLS_MAX) return `合計上限は1〜${CALLS_MAX}回です`
    if (!Number.isInteger(model.maxRevisions) || model.maxRevisions < 0 || model.maxRevisions > REVISIONS_MAX) return `差し戻し上限は0〜${REVISIONS_MAX}回です`
  }
  return null
}

/** 設定 → カスタムモデル: two models picked as one in the composer. */
export function CustomModelsSettings() {
  const server = useStore((state) => state.server)
  if (!server) return null
  return <div className="settings-section"><CustomModelList server={server} /></div>
}

function CustomModelList({ server }: { server: AppState }) {
  // Idle shutdown clears Codex's model and level list.
  const needsCodex = server.accounts.codex?.signedIn && !server.codexModels.length
  useEffect(() => {
    if (needsCodex) void request('codex.models').catch(() => {})
  }, [needsCodex])
  const saved = server.settings.customModels ?? []
  // The list the edits are made against; another window's save makes it stale, and the server checks it too.
  const [base, setBase] = useState(() => copy(saved))
  const [models, setModels] = useState(() => copy(saved))
  const [saving, setSaving] = useState(false)
  const [auth, setAuth] = useState<AuthConsentState>({ ready: false })
  const [authRevision, setAuthRevision] = useState(0)
  const groups = modelGroups(server, true, true)
  // A Claude Code worker runs without a screen, so how it is paid is agreed to first.
  const usesClaude = models.some((model) => model.worker.startsWith('claude:'))
  const workspace = server.settings.lastWorkspace ?? server.app.myPc
  const stale = !saving && !same(saved, base)
  const dirty = !same(models, base)
  const problem = problemOf(models, groups, server)
  const change = (index: number, patch: Partial<CustomModel>) =>
    setModels((previous) => previous.map((model, i) => i === index ? { ...model, ...patch } : model))
  const reload = () => { setBase(copy(saved)); setModels(copy(saved)) }
  const add = () => setModels((previous) => [...previous, {
    id: newId(), name: '', orchestrator: '', orchestratorEffort: '', worker: '', workerEffort: '', maxCalls: CALLS_MAX, maxRevisions: REVISIONS_DEFAULT, checkCommand: '',
  }])
  const save = async () => {
    if (saving || stale || problem || (usesClaude && !auth.ready)) return
    setSaving(true)
    try {
      if (usesClaude && !await act('claude.confirmAuth', { workspace, confirmation: auth.confirmation })) return
      const trimmed = models.map((model) => ({ ...model, name: model.name.trim(), checkCommand: model.checkCommand.trim() }))
      const result = await act('settings.update', { patch: { customModels: trimmed, customModelsBase: base } })
      if (result) {
        const next = result.settings.customModels ?? []
        setBase(copy(next))
        setModels(copy(next))
        if (usesClaude) { setAuth({ ready: false }); setAuthRevision((value) => value + 1) }
      }
    } finally { setSaving(false) }
  }

  return (
    <section className="account-card custom-model-list">
      {models.map((model, index) => (
        <div className="custom-model" key={model.id}>
          <div className="custom-model-head">
            <input value={model.name} maxLength={NAME_MAX} placeholder="名前" aria-label="名前" disabled={saving}
              onChange={(event) => change(index, { name: event.target.value })} />
            <button type="button" className="icon-button" title="削除" aria-label={`${model.name || '名前のないモデル'}を削除`} disabled={saving}
              onClick={() => setModels((previous) => previous.filter((_, i) => i !== index))}><Trash2 size={15} /></button>
          </div>
          <div className="ab-model-grid">
            <ModelField label="指揮役" value={model.orchestrator} currentName={modelDisplayName(server, model.orchestrator) ?? undefined} groups={groups} disabled={saving} wheel={false}
              effort={model.orchestratorEffort} efforts={orchestratorLevels(server, model)}
              allowDefaultEffort allowClearUnavailableEffort
              onEffort={(orchestratorEffort) => change(index, { orchestratorEffort })}
              onChange={(orchestrator) => change(index, { orchestrator, orchestratorEffort: '' })} />
            <ModelField label="作業役" value={model.worker} currentName={modelDisplayName(server, model.worker) ?? undefined} groups={groups} disabled={saving} wheel={false}
              effort={model.workerEffort} efforts={workflowOptions(model.workerEffort, workflowLevels(server.catalog, model.worker)) ?? []}
              allowDefaultEffort allowClearUnavailableEffort
              onEffort={(workerEffort) => change(index, { workerEffort })}
              onChange={(worker) => change(index, { worker, workerEffort: '' })} />
          </div>
          <div className="custom-model-row">
            <label title="1回の依頼で作業役に頼める回数（差し戻しを含む）">
              合計上限
              <input type="number" min={1} max={CALLS_MAX} value={model.maxCalls} disabled={saving}
                onChange={(event) => change(index, { maxCalls: Number(event.target.value) })} />
              回
            </label>
            <label title="同じ作業をやり直せる回数（初回を除く）">
              差し戻し上限
              <input type="number" min={0} max={REVISIONS_MAX} value={model.maxRevisions} disabled={saving}
                onChange={(event) => change(index, { maxRevisions: Number(event.target.value) })} />
              回
            </label>
          </div>
          <div className="custom-model-row">
            <input className="custom-model-check" value={model.checkCommand} placeholder="検証コマンド（任意）例: npm test" aria-label="検証コマンド" disabled={saving}
              onChange={(event) => change(index, { checkCommand: event.target.value })} />
          </div>
        </div>
      ))}
      {usesClaude && <ClaudeAuthConsent key={authRevision} workspace={workspace} customWorker onChange={setAuth} />}
      <div className="custom-model-actions">
        <button type="button" className="button" disabled={saving || models.length >= MODELS_MAX} onClick={add}><Plus size={14} /> 追加</button>
        <button type="button" className="button primary" disabled={saving || stale || (!dirty && !auth.confirmation) || Boolean(problem) || (usesClaude && !auth.ready)} onClick={() => void save()}>保存</button>
        {dirty && problem && <span className="form-error">{problem}</span>}
      </div>
      {stale && <div className="team-warning" role="alert">別の画面で変更されました。 <button type="button" className="button" disabled={saving} onClick={reload}>読み直す</button></div>}
    </section>
  )
}
