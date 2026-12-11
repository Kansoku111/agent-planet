import { useState } from 'react'
import { Plus, Trash2 } from 'lucide-react'
import { act, useStore } from '../store'
import { imeComposing } from '../drafts'
import type { TeamTag } from '../types'
import { MAX_TEAM_TAGS, TEAM_ROLE_HARNESS_MAX, TEAM_TAG_MAX } from '../../shared/team-limits.js'

/** Tags compare as the server does: trimmed, without case. */
const sameTag = (a: string, b: string) => a.trim().toLowerCase() === b.trim().toLowerCase()

/** The starred tags of team children: the same list a child's tag editor offers. */
export function TeamTagsCard() {
  const tags = useStore((state) => state.server?.settings.teamTags) ?? []
  // The saved tag open for editing, '' for a new one.
  const [editing, setEditing] = useState<string | null>(null)
  return (
    <section className="account-card team-tags">
      <div className="account-head">
        <h3>保存したタグ <span className="muted">{tags.length} / {MAX_TEAM_TAGS}</span></h3>
        <button type="button" className="button ghost" disabled={tags.length >= MAX_TEAM_TAGS || editing === ''} onClick={() => setEditing('')}>
          <Plus size={14} /> 追加
        </button>
      </div>
      {!tags.length && editing !== '' && <p className="muted">チームの設定でタグに☆を付けると、ここに並びます。</p>}
      {editing === '' && <TagEditor tags={tags} onDone={() => setEditing(null)} />}
      {tags.map((role) => editing === role.tag
        ? <TagEditor key={role.tag} saved={role} tags={tags} onDone={() => setEditing(null)} />
        : <button type="button" key={role.tag} className="team-tag-row" onClick={() => setEditing(role.tag)}>
          <span className="team-role-chip">{role.tag}</span>
          <span className="team-tag-harness">{role.harness}</span>
        </button>)}
    </section>
  )
}

function TagEditor({ saved, tags, onDone }: { saved?: TeamTag; tags: TeamTag[]; onDone: () => void }) {
  const [tag, setTag] = useState(saved?.tag ?? '')
  const [harness, setHarness] = useState(saved?.harness ?? '')
  // Deleting takes a second press.
  const [removing, setRemoving] = useState(false)
  const [busy, setBusy] = useState(false)
  const name = tag.trim()
  const taken = tags.some((other) => other.tag !== saved?.tag && sameTag(other.tag, name))
  const changed = name !== (saved?.tag ?? '') || harness.trim() !== (saved?.harness ?? '')
  const ready = Boolean(name) && !taken && changed && !busy
  const send = async (patch: Record<string, { harness?: string | null; from?: string } | null>) => {
    setBusy(true)
    const done = await act('settings.update', { patch: { teamTags: patch } })
    setBusy(false)
    if (done) onDone()
  }
  // A new name takes the old one's place in the list.
  const save = () => { if (ready) void send({ [name]: { harness: harness.trim() || null, ...(saved && saved.tag !== name ? { from: saved.tag } : {}) } }) }
  return (
    <div className="team-tag-edit">
      <input value={tag} maxLength={TEAM_TAG_MAX} placeholder="タグ（例: レビュー）" aria-label="タグ" autoFocus
        onChange={(event) => setTag(event.target.value)}
        onKeyDown={(event) => { if (event.key === 'Enter' && !imeComposing(event)) { event.preventDefault(); save() } }} />
      <textarea value={harness} maxLength={TEAM_ROLE_HARNESS_MAX} rows={3} placeholder="この役の子への指示（任意）" aria-label="タグのハーネス"
        onChange={(event) => setHarness(event.target.value)} />
      {taken && <p className="form-error">同じタグがあります</p>}
      <div className="team-tag-actions">
        {saved && (removing
          ? <button type="button" className="button danger small team-tag-remove" autoFocus disabled={busy} onClick={() => void send({ [saved.tag]: null })}>削除</button>
          : <button type="button" className="icon-button team-tag-remove" title="削除" aria-label={`タグ「${saved.tag}」を削除`} onClick={() => setRemoving(true)}><Trash2 size={15} /></button>)}
        <button type="button" className="button" disabled={busy} onClick={onDone}>キャンセル</button>
        <button type="button" className="button primary" disabled={!ready} onClick={save}>保存</button>
      </div>
    </div>
  )
}
