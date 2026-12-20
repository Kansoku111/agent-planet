import { useEffect, useRef, useState, type PointerEvent as ReactPointerEvent } from 'react'
import { ChevronDown, ChevronLeft, ChevronRight, FolderOpen, GripVertical, Languages, Loader2, Trash2 } from 'lucide-react'
import { request, toast, useStore } from '../../store'
import { requestErrorMessage } from '../../rpc-client'
import { workspaceLabel } from '../../util'
import { openRef } from '../FileRef'
import { ConfirmDialog } from '../Modal'
import { ClaudeAuthConsent } from '../ClaudeAuthConsent'
import type { AuthConsentState } from '../../team-auth-consent'
import { FavoriteSkillButton, saveSkillButtons, SKILL_BUTTONS_MAX, useSkillButtons } from '../SkillFavorites'
import { Dropdown, MenuDivider, MenuItem } from '../Popover'
import { ImproveKindItems } from '../ImproveMenu'
import { openImproveTask, type Audit, type ImproveKind } from '../../improve'

interface SkillEntry {
  name: string
  description: string
  /** Cached Japanese translation of the description. */
  descriptionJa?: string
  /** Not Japanese and not translated yet. */
  translatable?: boolean
  scope: 'project' | 'user' | 'bundled'
  root: string
  file: string
  /** The folder (or flat file) that deleting the skill removes. */
  target: string
  /** False when a same-named skill with a higher precedence wins. */
  active: boolean
  userInvocable: boolean
  modelInvocable: boolean
  /** Changed since the copy its last improvement took: it can be put back. */
  improved?: boolean
}

const ENGINES = [
  { id: 'haiku', label: 'Haiku', service: 'Claude Code' },
  { id: 'luna', label: 'Luna', service: 'Codex（ChatGPT）' },
] as const

const SCOPES: { id: SkillEntry['scope']; label: string }[] = [
  { id: 'project', label: 'プロジェクト' },
  { id: 'user', label: 'ユーザー' },
  { id: 'bundled', label: '組み込み' },
]

const moved = (names: string[], from: number, to: number) => {
  const next = [...names]
  next.splice(to, 0, ...next.splice(from, 1))
  return next
}

/** Drag (or arrow keys on) a row's grip to reorder the starred skills; the order is the Skills button's. */
function useReorder(names: string[]) {
  const [drag, setDrag] = useState<{ from: number; to: number; id: number } | null>(null)
  const rows = useRef(new Map<string, HTMLDivElement>())
  const mids = useRef<number[]>([])
  const order = drag ? moved(names, drag.from, drag.to) : names
  const save = (next: string[]) => { if (next.join('\n') !== names.join('\n')) void saveSkillButtons(next) }
  const grip = (name: string) => {
    const from = names.indexOf(name)
    return {
      onPointerDown: (event: ReactPointerEvent<HTMLButtonElement>) => {
        if (event.pointerType === 'mouse' && event.button !== 0) return
        try { event.currentTarget.setPointerCapture(event.pointerId) } catch { /* the pointer is already gone */ }
        // Row midpoints as laid out before the drag, so the preview moving rows does not feed back.
        mids.current = names.map((entry) => {
          const box = rows.current.get(entry)?.getBoundingClientRect()
          return box ? box.top + box.height / 2 : 0
        })
        setDrag({ from, to: from, id: event.pointerId })
      },
      onPointerMove: (event: ReactPointerEvent<HTMLButtonElement>) => {
        if (!drag || drag.id !== event.pointerId) return
        const to = mids.current.filter((mid, at) => at !== drag.from && mid < event.clientY).length
        if (to !== drag.to) setDrag({ ...drag, to })
      },
      onPointerUp: (event: ReactPointerEvent<HTMLButtonElement>) => {
        if (!drag || drag.id !== event.pointerId) return
        save(moved(names, drag.from, drag.to))
        setDrag(null)
      },
      onPointerCancel: () => setDrag(null),
      onKeyDown: (event: React.KeyboardEvent<HTMLButtonElement>) => {
        const to = from + (event.key === 'ArrowUp' ? -1 : event.key === 'ArrowDown' ? 1 : 0)
        if (to === from || to < 0 || to >= names.length) return
        event.preventDefault()
        save(moved(names, from, to))
      },
    }
  }
  const ref = (name: string) => (element: HTMLDivElement | null) => {
    if (element) rows.current.set(name, element)
    else rows.current.delete(name)
  }
  return { order, dragging: drag ? names[drag.from] : null, grip, ref }
}

/** Settings → Skills: what the agent can load in a project, and which skill wins a name clash. */
export function SkillsSettings() {
  const buttons = useSkillButtons()
  const reorder = useReorder(buttons)
  const myPc = useStore((state) => state.server?.app.myPc)
  const names = useStore((state) => state.server?.settings.projectNames)
  const known = useStore((state) => state.server?.settings.workspaces) ?? []
  const initial = useStore((state) => state.draft.workspace ?? state.server?.settings.lastWorkspace ?? myPc ?? null)
  const [workspace, setWorkspace] = useState(initial)
  const [skills, setSkills] = useState<SkillEntry[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [translating, setTranslating] = useState(false)
  const [confirmTranslate, setConfirmTranslate] = useState(false)
  const [engine, setEngine] = useState<(typeof ENGINES)[number]['id']>('haiku')
  // Haiku runs only on a way of paying the user agreed to; the dialog can ask for it.
  const [auth, setAuth] = useState<AuthConsentState>({ ready: false })
  const [deleting, setDeleting] = useState<SkillEntry | null>(null)
  const [removing, setRemoving] = useState(false)
  // Uses in the last 30 days by name, from every kind of task.
  const [uses, setUses] = useState<Record<string, number> | null>(null)
  const [audit, setAudit] = useState<Audit | null>(null)
  const [improving, setImproving] = useState<string | null>(null)
  const [restoring, setRestoring] = useState<SkillEntry | null>(null)
  const busy = translating || removing || improving !== null || deleting !== null || restoring !== null || confirmTranslate
  const workspaces = workspace && !known.includes(workspace) ? [workspace, ...known] : known

  useEffect(() => {
    if (!workspace) return
    let active = true
    setSkills(null)
    setError(null)
    setUses(null)
    load(workspace).then((result) => {
      if (active) setSkills(result.skills)
    }).catch((reason) => { if (active) setError(requestErrorMessage(reason)) })
    // Reading every saved conversation takes a while the first time; the list does not wait.
    request<{ counts: Record<string, number> }>('skills.usage', { workspace }).then((result) => {
      if (active) setUses(result.counts)
    }).catch(() => { if (active) setUses({}) })
    return () => { active = false }
  }, [workspace])

  const load = (target: string) => request<{ skills: SkillEntry[] }>('skills.overview', { workspace: target })

  const translate = async () => {
    if (!workspace) return
    setTranslating(true)
    try {
      const authConfirmation = engine === 'haiku' ? auth.confirmation : undefined
      await request('skills.translate', { workspace, engine, authConfirmation })
    } catch (reason) {
      toast(requestErrorMessage(reason), 'error')
    }
    // Reload either way: batches that finished before a failure are already saved.
    try {
      setSkills((await load(workspace)).skills)
    } catch (reason) { setError(requestErrorMessage(reason)) }
    setTranslating(false)
  }

  const remove = async (skill: SkillEntry) => {
    if (!workspace) return
    setRemoving(true)
    try {
      await request('skills.delete', { workspace, file: skill.file, target: skill.target })
      toast(`${skill.name} を削除しました`, 'success')
    } catch (reason) {
      toast(requestErrorMessage(reason), 'error')
    }
    // Reload either way: the list may have changed under us.
    try {
      setSkills((await load(workspace)).skills)
      setError(null)
    } catch (reason) { setError(requestErrorMessage(reason)) }
    setRemoving(false)
  }

  const improve = async (target: SkillEntry | Audit, kind: ImproveKind) => {
    if (!workspace) return
    setImproving(typeof target === 'string' ? 'audit' : target.file)
    try {
      await openImproveTask(kind, workspace, target)
    } catch (reason) {
      toast(requestErrorMessage(reason), 'error')
    }
    setImproving(null)
  }

  const restore = async (skill: SkillEntry) => {
    if (!workspace) return
    try {
      await request('skills.restore', { workspace, file: skill.file, target: skill.target })
      toast(`${skill.name} を元に戻しました`, 'success')
      setSkills((await load(workspace)).skills)
    } catch (reason) {
      toast(requestErrorMessage(reason), 'error')
    }
  }

  const reveal = (skill: SkillEntry) => {
    openRef(skill.file, null, 'reveal').catch((reason) => toast(requestErrorMessage(reason), 'error'))
  }

  const row = (skill: SkillEntry) => (
    <div key={skill.file} className={`skill-row ${skill.active ? '' : 'shadowed'}`}>
      <div className="skill-main">
        <div className="skill-title">
          <strong>{skill.name}</strong>
          <code>{skill.root}</code>
          {!skill.active && <span className="badge danger">上書きされています</span>}
          {!skill.userInvocable && !skill.modelInvocable && <span className="badge">呼び出し不可</span>}
          {!skill.userInvocable && skill.modelInvocable && <span className="badge">自動のみ</span>}
          {skill.userInvocable && !skill.modelInvocable && <span className="badge">手動のみ</span>}
        </div>
        <p>{skill.descriptionJa ?? skill.description}</p>
      </div>
      <span className="skill-uses" title="過去30日の使用回数">{uses ? `${uses[skill.name] ?? 0}回` : ''}</span>
      {skill.scope !== 'bundled' && (
        <Dropdown portal placement="bottom" align="right" width={140}
          trigger={({ toggle }) => (
            <button type="button" className="button small" disabled={busy || (!uses?.[skill.name] && !skill.improved)} onClick={toggle}>
              {improving === skill.file && <Loader2 size={14} className="spin" />}改善
            </button>
          )}>
          {(close) => (
            <ImproveKindItems
              kinds={uses?.[skill.name] ? undefined : []}
              restorable={Boolean(skill.improved)}
              onPick={(kind) => { close(); void improve(skill, kind) }}
              onRestore={() => { close(); setRestoring(skill) }}
            />
          )}
        </Dropdown>
      )}
      <FavoriteSkillButton name={skill.name} />
      <button type="button" className="icon-button small" onClick={() => reveal(skill)} title="場所を表示" aria-label={`${skill.name} の場所を表示`}>
        <FolderOpen size={14} />
      </button>
      {skill.scope !== 'bundled' && (
        <button type="button" className="icon-button small" disabled={busy} onClick={() => setDeleting(skill)} title="削除" aria-label={`${skill.name} を削除`}>
          <Trash2 size={14} />
        </button>
      )}
    </div>
  )

  return (
    <div className="settings-section skills-settings">
      <div className="skills-bar">
        {workspaces.length > 0 && (
          <select value={workspace ?? ''} disabled={busy} onChange={(event) => setWorkspace(event.target.value)} aria-label="プロジェクト">
            {workspaces.map((entry) => <option key={entry} value={entry}>{workspaceLabel(entry, myPc, names)}</option>)}
          </select>
        )}
        {skills?.some((skill) => skill.translatable) && (
          <button type="button" className="button" disabled={busy} onClick={() => setConfirmTranslate(true)} title="説明を日本語に翻訳します">
            {translating ? <Loader2 size={14} className="spin" /> : <Languages size={14} />} 日本語にする
          </button>
        )}
        <Dropdown portal placement="bottom" align="right" width={190} onClose={() => setAudit(null)}
          trigger={({ toggle, open }) => (
            <button type="button" className="button" disabled={busy || !workspace} onClick={toggle} aria-haspopup="menu" aria-expanded={open}>
              {improving === 'audit' && <Loader2 size={14} className="spin" />}一括監査 <ChevronDown size={14} />
            </button>
          )}>
          {(close) => audit ? (
            <>
              <MenuItem icon={<ChevronLeft size={14} />} label={audit === 'skills.audit' ? 'Skills 全体' : 'AGENTS.md 全体'} onSelect={() => setAudit(null)} />
              <MenuDivider />
              <ImproveKindItems onPick={(kind) => { close(); void improve(audit, kind) }} />
            </>
          ) : (
            <>
              <MenuItem label="Skills 全体" hint={<ChevronRight size={14} />} onSelect={() => setAudit('skills.audit')} />
              <MenuItem label="AGENTS.md 全体" hint={<ChevronRight size={14} />} onSelect={() => setAudit('agentsMd.audit')} />
            </>
          )}
        </Dropdown>
      </div>
      {error && <p className="notice notice-warning" role="alert">{error}</p>}
      {!error && !skills && workspace && <p className="skill-empty">読み込み中…</p>}
      {skills && !skills.length && <p className="skill-empty">skills はありません</p>}
      {skills && buttons.length > 0 && (
        <section className="skill-group">
          <h3>お気に入り <span className="skill-count">{buttons.length}/{SKILL_BUTTONS_MAX}</span></h3>
          {reorder.order.map((name) => {
            const skill = skills.find((entry) => entry.name === name && entry.active)
            const handle = (
              <button type="button" className="icon-button small skill-grip" {...reorder.grip(name)}
                title="ドラッグで並べ替え" aria-label={`${name} の順番を変える（上下キー）`}>
                <GripVertical size={14} />
              </button>
            )
            return (
              <div key={name} ref={reorder.ref(name)} className={`skill-favorite-row ${reorder.dragging === name ? 'dragging' : ''}`}>
                {handle}
                {skill ? row(skill) : (
                  <div className="skill-row missing">
                    <div className="skill-main"><div className="skill-title"><strong>{name}</strong></div></div>
                    <FavoriteSkillButton name={name} />
                  </div>
                )}
              </div>
            )
          })}
        </section>
      )}
      {skills && SCOPES.map(({ id, label }) => {
        const rows = skills.filter((skill) => skill.scope === id && !(skill.active && buttons.includes(skill.name)))
        if (!rows.length) return null
        return (
          <section key={id} className="skill-group">
            <h3>{label}</h3>
            {rows.map(row)}
          </section>
        )
      })}
      {confirmTranslate && (
        <ConfirmDialog
          title="説明を日本語にしますか？"
          body={(
            <>
              <div className="segmented" role="radiogroup" aria-label="翻訳モデル">
                {ENGINES.map(({ id, label }) => (
                  <button key={id} type="button" role="radio" aria-checked={engine === id} className={engine === id ? 'on' : ''} onClick={() => setEngine(id)}>
                    {label}
                  </button>
                ))}
              </div>
              <p>{ENGINES.find((entry) => entry.id === engine)?.service} を使用します（推論 low）。課金・利用枠を消費する場合があります。</p>
              {engine === 'haiku' && workspace && <ClaudeAuthConsent workspace={workspace} translation onChange={setAuth} />}
            </>
          )}
          confirmLabel="翻訳する"
          disabled={engine === 'haiku' && !auth.ready}
          onConfirm={() => void translate()}
          onClose={() => setConfirmTranslate(false)}
        />
      )}
      {restoring && (
        <ConfirmDialog
          title={`${restoring.name} を改善前に戻しますか？`}
          body={<code>{restoring.target}</code>}
          confirmLabel="元に戻す"
          danger
          onConfirm={() => void restore(restoring)}
          onClose={() => setRestoring(null)}
        />
      )}
      {deleting && (
        <ConfirmDialog
          title={`${deleting.name} を削除しますか？`}
          body={<><p>次の場所を完全に削除します。元に戻せません。他のツールと共有している場合、そちらからも消えます。</p><code>{deleting.target}</code></>}
          confirmLabel="削除"
          danger
          onConfirm={() => void remove(deleting)}
          onClose={() => setDeleting(null)}
        />
      )}
    </div>
  )
}
