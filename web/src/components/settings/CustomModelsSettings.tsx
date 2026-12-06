import { useState } from 'react'
import { Plus, Trash2 } from 'lucide-react'
import { act, useStore } from '../../store'
import type { AppState, CustomModel } from '../../types'
import { ModelField, groupsHold, modelGroups } from '../WorkflowModelField'
import { workflowLevels, workflowOptions } from '../../../shared/workflow-effort.js'

/** The server's limits (crates/ad-config/src/settings/mod.rs). */
const MODELS_MAX = 20
const NAME_MAX = 40
const CALLS_MAX = 30
const CALLS_DEFAULT = 6

const copy = (list: CustomModel[]) => list.map((model) => ({ ...model }))
const same = (a: CustomModel[], b: CustomModel[]) => JSON.stringify(a) === JSON.stringify(b)
/** Lower-case letters, digits and hyphens, as the server takes them; also outside a secure context. */
const newId = () => `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`

type Groups = ReturnType<typeof modelGroups>

/** The first reason the list cannot be saved, or null. */
function problemOf(models: CustomModel[], groups: Groups): string | null {
  const names = new Set<string>()
  for (const model of models) {
    const name = model.name.trim()
    if (!name) return '名前を入力してください'
    if (name.length > NAME_MAX) return `名前は${NAME_MAX}文字までです`
    if (names.has(name)) return `「${name}」が重複しています`
    names.add(name)
    if (!groupsHold(groups, model.orchestrator)) return `「${name}」の指揮役を選んでください`
    if (!groupsHold(groups, model.worker)) return `「${name}」の作業役を選んでください`
    if (!Number.isInteger(model.maxCalls) || model.maxCalls < 1 || model.maxCalls > CALLS_MAX) return `上限は1〜${CALLS_MAX}回です`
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
  const saved = server.settings.customModels ?? []
  // The list the edits are made against; another window's save makes it stale, and the server checks it too.
  const [base, setBase] = useState(() => copy(saved))
  const [models, setModels] = useState(() => copy(saved))
  const [saving, setSaving] = useState(false)
  // Only this app's own models: Claude Code, Codex and Antigravity run loops of their own.
  const groups = modelGroups(server).filter((group) => group.id !== 'claude-code')
  const stale = !saving && !same(saved, base)
  const dirty = !same(models, base)
  const problem = problemOf(models, groups)
  const change = (index: number, patch: Partial<CustomModel>) =>
    setModels((previous) => previous.map((model, i) => i === index ? { ...model, ...patch } : model))
  const reload = () => { setBase(copy(saved)); setModels(copy(saved)) }
  const add = () => setModels((previous) => [...previous, {
    id: newId(), name: '', orchestrator: '', worker: '', workerEffort: '', maxCalls: CALLS_DEFAULT, checkCommand: '',
  }])
  const save = async () => {
    if (saving || stale || problem) return
    setSaving(true)
    try {
      const trimmed = models.map((model) => ({ ...model, name: model.name.trim(), checkCommand: model.checkCommand.trim() }))
      const result = await act('settings.update', { patch: { customModels: trimmed, customModelsBase: base } })
      if (result) {
        const next = result.settings.customModels ?? []
        setBase(copy(next))
        setModels(copy(next))
      }
    } finally { setSaving(false) }
  }

  return (
    <section className="account-card custom-models">
      {models.map((model, index) => (
        <div className="custom-model" key={model.id}>
          <div className="custom-model-head">
            <input value={model.name} maxLength={NAME_MAX} placeholder="名前" aria-label="名前" disabled={saving}
              onChange={(event) => change(index, { name: event.target.value })} />
            <button type="button" className="icon-button" title="削除" aria-label={`${model.name || '名前のないモデル'}を削除`} disabled={saving}
              onClick={() => setModels((previous) => previous.filter((_, i) => i !== index))}><Trash2 size={15} /></button>
          </div>
          <div className="ab-model-grid">
            <ModelField label="指揮役" value={model.orchestrator} groups={groups} disabled={saving} wheel={false} hideEffort
              effort="" efforts={[]} onEffort={() => {}} onChange={(orchestrator) => change(index, { orchestrator })} />
            <ModelField label="作業役" value={model.worker} groups={groups} disabled={saving} wheel={false}
              effort={model.workerEffort} efforts={workflowOptions(model.workerEffort, workflowLevels(server.catalog, model.worker)) ?? []}
              allowDefaultEffort allowClearUnavailableEffort
              onEffort={(workerEffort) => change(index, { workerEffort })}
              onChange={(worker) => change(index, { worker, workerEffort: '' })} />
          </div>
          <div className="custom-model-row">
            <label title="1回の依頼で作業役に頼める回数">
              上限
              <input type="number" min={1} max={CALLS_MAX} value={model.maxCalls} disabled={saving}
                onChange={(event) => change(index, { maxCalls: Number(event.target.value) })} />
              回
            </label>
            <input className="custom-model-check" value={model.checkCommand} placeholder="検証コマンド（任意）例: npm test" aria-label="検証コマンド" disabled={saving}
              onChange={(event) => change(index, { checkCommand: event.target.value })} />
          </div>
        </div>
      ))}
      <div className="custom-models-actions">
        <button type="button" className="button" disabled={saving || models.length >= MODELS_MAX} onClick={add}><Plus size={14} /> 追加</button>
        <button type="button" className="button primary" disabled={saving || stale || !dirty || Boolean(problem)} onClick={() => void save()}>保存</button>
        {dirty && problem && <span className="form-error">{problem}</span>}
      </div>
      {stale && <div className="team-warning" role="alert">別の画面で変更されました。 <button type="button" className="button" disabled={saving} onClick={reload}>読み直す</button></div>}
    </section>
  )
}
