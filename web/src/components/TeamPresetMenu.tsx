import { useState } from 'react'
import { Bookmark, Trash2 } from 'lucide-react'
import { act } from '../store'
import { imeComposing } from '../drafts'
import { isRetiredProvider } from '../model-selection'
import type { TeamModelChoice, TeamPreset, TeamSettings } from '../types'
import { MAX_TEAM_PRESETS, TEAM_PRESET_NAME_MAX } from '../../shared/team-limits.js'
import { Dropdown, MenuDivider, MenuItem } from './Popover'

/** What a preset holds, in one comparable form. */
const contents = ({ maxChildren, models = [] }: { maxChildren: number; models?: TeamModelChoice[] }) =>
  JSON.stringify([maxChildren, models.map((entry) => [entry.provider, entry.model, entry.effort ?? null, entry.tag?.trim() || null, entry.harness?.trim() || null])])

/**
 * Saved sets of child models and how many may be open. Loading one changes only the
 * dialog's draft; saving and deleting take effect at once.
 */
export function TeamPresetMenu({ presets, config, onChange }: {
  presets: TeamPreset[]
  config: TeamSettings
  onChange: (patch: Record<string, unknown>) => void
}) {
  const [name, setName] = useState('')
  // Deleting takes a second press. A dialog over the team's own would close both on Escape.
  const [removing, setRemoving] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)
  const models = config.models ?? []
  const wanted = name.trim()
  const exists = presets.some((preset) => preset.name === wanted)
  const savable = Boolean(wanted) && models.length > 0 && !models.some((entry) => isRetiredProvider(entry.provider))
    && (exists || presets.length < MAX_TEAM_PRESETS)
  const current = contents(config)
  /** One name at a time (null removes it), so that other windows' presets stay. */
  const store = (key: string, preset: Omit<TeamPreset, 'name'> | null) => act('settings.update', { patch: { teamPresets: { [key]: preset } } })
  const save = async () => {
    if (!savable || saving) return
    setSaving(true)
    if (await store(wanted, { maxChildren: config.maxChildren, models })) setName('')
    setSaving(false)
  }
  return (
    <Dropdown placement="bottom" align="right" portal width={300} onClose={() => { setName(''); setRemoving(null) }}
      trigger={({ toggle, open }) => (
        <button type="button" className="button ghost" aria-haspopup="menu" aria-expanded={open} onClick={toggle}><Bookmark size={14} /> プリセット</button>
      )}>
      {(close) => <>
        {presets.length > 0 && <>
          <div className="menu-scroll short">
            {presets.map((preset) => (
              <div className="team-preset-row" key={preset.name}>
                <MenuItem label={preset.name} hint={`${preset.models.length}モデル・${preset.maxChildren}人`} selected={contents(preset) === current}
                  onSelect={() => { onChange({ models: preset.models, maxChildren: preset.maxChildren }); close() }} />
                {removing === preset.name
                  ? <button type="button" className="button danger small" autoFocus onClick={() => { setRemoving(null); void store(preset.name, null) }}>削除</button>
                  : <button type="button" className="icon-button" title="削除" aria-label={`プリセット「${preset.name}」を削除`} onClick={() => setRemoving(preset.name)}><Trash2 size={14} /></button>}
              </div>
            ))}
          </div>
          <MenuDivider />
        </>}
        <form className="team-preset-save" onSubmit={(event) => { event.preventDefault(); void save() }}>
          <input value={name} maxLength={TEAM_PRESET_NAME_MAX} placeholder="今の構成に名前を付ける" aria-label="プリセット名"
            onChange={(event) => setName(event.target.value)}
            onKeyDown={(event) => {
              // The menu's own keys would take the arrows from the text.
              event.stopPropagation()
              if (event.key === 'Enter' && imeComposing(event)) event.preventDefault()
            }} />
          <button type="submit" className="button" disabled={!savable || saving}>{exists ? '上書き' : '保存'}</button>
        </form>
      </>}
    </Dropdown>
  )
}
