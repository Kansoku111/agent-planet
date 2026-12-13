import { useState, type RefObject } from 'react'
import { createPortal } from 'react-dom'
import { Bookmark, ChevronDown, Pencil, Plus, Settings2, Star, Trash2 } from 'lucide-react'
import { getDraft, setDraft } from '../drafts'
import { messageId } from '../outbox'
import { act, useStore } from '../store'
import type { PromptPreset } from '../types'
import { workspaceLabel } from '../util'
import { Modal } from './Modal'
import { Dropdown, MenuDivider, MenuHeading, MenuItem } from './Popover'

const save = (id: string, patch: Partial<Omit<PromptPreset, 'id'>> | null) =>
  act('settings.update', { patch: { promptPresets: { [id]: patch } } })

type Props = {
  workspace: string | null
  draftKey: string
  input: RefObject<HTMLTextAreaElement | null>
  home?: boolean
}

export function PromptPresets({ workspace, draftKey, input, home }: Props) {
  const presets = useStore((state) => state.server?.settings.promptPresets)
  const myPc = useStore((state) => state.server?.app.myPc)
  const names = useStore((state) => state.server?.settings.projectNames)
  const [dialog, setDialog] = useState<'add' | 'manage' | null>(null)
  // An older server would silently ignore this settings patch.
  if (!presets) return null
  const label = (path: string | null) => path ? workspaceLabel(path, myPc, names) : '共通'
  const insert = (text: string) => {
    // Read at selection time: opening the menu can commit pending IME text.
    const draft = getDraft(draftKey)
    const separator = draft && !draft.endsWith('\n') ? '\n' : ''
    setDraft(draftKey, draft + separator + text)
    const field = input.current
    field?.focus()
    requestAnimationFrame(() => {
      if (field && field === input.current) field.setSelectionRange(field.value.length, field.value.length)
    })
  }
  return <>
    <Dropdown portal width={300} placement={home ? 'bottom' : 'top'} align={home ? 'right' : 'left'}
      trigger={({ open, toggle }) => (
        <button type="button" className={home ? `chip workspace-chip ${open ? 'active' : ''}` : 'icon-button'}
          title="指示文プリセット" aria-label="指示文プリセット" aria-haspopup="menu" aria-expanded={open} onClick={toggle}>
          <Bookmark size={home ? 14 : 16} />{home && <>プリセット<ChevronDown size={13} /></>}
        </button>
      )}>
      {(close) => {
        const visible = presets.filter((entry) => !entry.workspace || entry.workspace === workspace)
        const groups = [
          { title: 'お気に入り', entries: visible.filter((entry) => entry.favorite) },
          { title: label(workspace), entries: visible.filter((entry) => entry.workspace && !entry.favorite) },
          { title: '共通', entries: visible.filter((entry) => !entry.workspace && !entry.favorite) },
        ]
        return <>
          <div className="menu-scroll">
            {groups.map(({ title, entries }, index) => entries.length > 0 && <div key={index}>
              <MenuHeading><span className="menu-label">{title}</span></MenuHeading>
              {entries.map((entry) => <div className="prompt-preset-row" key={entry.id}>
                <MenuItem label={<span title={entry.text}>{entry.name}</span>} onSelect={() => { close(); insert(entry.text) }} />
                <button type="button" className="icon-button" aria-pressed={entry.favorite}
                  aria-label={`${entry.name} をお気に入り${entry.favorite ? 'から外す' : 'に追加'}`}
                  onClick={() => void save(entry.id, { favorite: !entry.favorite })}>
                  <Star size={15} fill={entry.favorite ? 'currentColor' : 'none'} />
                </button>
              </div>)}
            </div>)}
            {!visible.length && <div className="menu-empty">プリセットはありません</div>}
          </div>
          <MenuDivider />
          <div className="prompt-preset-row">
            <MenuItem icon={<Plus size={15} />} label="追加" onSelect={() => { close(); setDialog('add') }} />
            <MenuItem icon={<Settings2 size={15} />} label="管理" onSelect={() => { close(); setDialog('manage') }} />
          </div>
        </>
      }}
    </Dropdown>
    {dialog && createPortal(<PresetDialog presets={presets} workspace={workspace} label={label}
      add={dialog === 'add'} onClose={() => setDialog(null)} />, document.body)}
  </>
}

function PresetDialog({ presets, workspace, label, add, onClose }: {
  presets: PromptPreset[]
  workspace: string | null
  label: (path: string | null) => string
  add: boolean
  onClose: () => void
}) {
  const blank = (): PromptPreset => ({ id: '', name: '', text: '', workspace: null, favorite: false })
  const [entry, setEntry] = useState<PromptPreset | null>(() => add ? blank() : null)
  const [removing, setRemoving] = useState(false)
  const [saving, setSaving] = useState(false)
  const close = () => { if (!saving) onClose() }
  if (!entry) return <Modal title="プリセットの管理" onClose={close} width={440}>
    <div className="modal-body prompt-preset-list">
      {presets.map((item) => (
        <button type="button" key={item.id} className="menu-item" onClick={() => setEntry(item)}>
          <span className="menu-text">
            <span className="menu-label">{item.name}</span>
            <span className="menu-label menu-description" title={item.workspace ?? undefined}>{label(item.workspace)}</span>
          </span>
          <Pencil size={14} />
        </button>
      ))}
      {!presets.length && <div className="menu-empty">プリセットはありません</div>}
    </div>
    <div className="modal-actions"><button type="button" className="button" onClick={() => setEntry(blank())}><Plus size={14} />追加</button></div>
  </Modal>

  const submit = async () => {
    const { id, name, text, workspace } = entry
    setSaving(true)
    const result = await save(id || messageId(), removing ? null : { name, text, workspace })
    setSaving(false)
    if (!result) return
    if (add) onClose()
    else { setRemoving(false); setEntry(null) }
  }
  const scopes = new Set([workspace, presets.find((item) => item.id === entry.id)?.workspace, entry.workspace])
  return <Modal title={removing ? 'プリセットを削除' : `プリセットの${entry.id ? '編集' : '追加'}`} onClose={close}>
    {removing ? <div className="modal-body">「{entry.name}」を削除しますか？</div> : (
      <div className="modal-body prompt-preset-fields">
        <label>名前<input maxLength={60} value={entry.name} onChange={(event) => setEntry({ ...entry, name: event.target.value })} /></label>
        <label>指示文<textarea rows={8} maxLength={20000} value={entry.text} onChange={(event) => setEntry({ ...entry, text: event.target.value })} /></label>
        <label>使用範囲<select value={entry.workspace ?? ''} onChange={(event) => setEntry({ ...entry, workspace: event.target.value || null })}>
          <option value="">共通</option>
          {[...scopes].map((path) => path && <option key={path} value={path} title={path}>{label(path)}</option>)}
        </select></label>
      </div>
    )}
    <div className="modal-actions">
      {entry.id && !removing && <button type="button" className="icon-button prompt-preset-delete" aria-label="プリセットを削除" disabled={saving} onClick={() => setRemoving(true)}><Trash2 size={16} /></button>}
      <button type="button" className="button" disabled={saving} onClick={() => removing ? setRemoving(false) : add ? close() : setEntry(null)}>キャンセル</button>
      <button type="button" className={`button ${removing ? 'danger' : 'primary'}`}
        disabled={saving || (!removing && (!entry.name.trim() || !entry.text.trim()))} onClick={() => void submit()}>{removing ? '削除' : '保存'}</button>
    </div>
  </Modal>
}
