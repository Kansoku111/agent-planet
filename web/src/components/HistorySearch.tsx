import { useEffect, useRef, useState, type FormEvent } from 'react'
import { Search } from 'lucide-react'
import { act, getState, navigate, useStore } from '../store'
import { workspaceLabel } from '../util'
import { Modal } from './Modal'

interface Hit {
  session_id: string
  message: number
  title: string
  workspace: string
  snippet: string
}

interface Results { results: Hit[]; next_offset: number | null }

function destination(hit: Hit) {
  const [view, id] = hit.session_id.split(':')
  const server = getState().server
  if (!server || !id) return null
  switch (view) {
    case 'agy': return server.agyTasks?.some((task) => task.id === id) ? { view, id } as const : null
    case 'codex': return server.codexTasks?.some((task) => task.id === id) ? { view, id } as const : null
    case 'terminal': return server.terminals.some((task) => task.id === id) ? { view, id } as const : null
    case 'thread': return server.threads.some((task) => task.id === id) ? { view, id } as const : null
    default: return null
  }
}

export function HistorySearch({ initial, onClose }: { initial: string; onClose: () => void }) {
  const [query, setQuery] = useState(initial)
  const [found, setFound] = useState<(Results & { query: string }) | null>(null)
  const [busy, setBusy] = useState(false)
  const input = useRef<HTMLInputElement>(null)
  useEffect(() => {
    const frame = requestAnimationFrame(() => input.current?.focus())
    return () => cancelAnimationFrame(frame)
  }, [])
  const myPc = useStore((state) => state.server?.app.myPc)
  const names = useStore((state) => state.server?.settings.projectNames)
  const search = async (term: string, offset = 0) => {
    if (!term.trim() || busy) return
    setBusy(true)
    const result = await act<Results>('history.search', { query: term, offset })
    if (result) setFound((previous) => ({ ...result, query: term, results: offset && previous ? [...previous.results, ...result.results] : result.results }))
    setBusy(false)
  }
  const submit = (event: FormEvent) => {
    event.preventDefault()
    void search(query.trim())
  }
  const next = found?.query === query.trim() ? found.next_offset : null
  return <Modal title="会話履歴を検索" onClose={onClose} width={620} className="history-search">
    <form className="modal-body history-search-form" onSubmit={submit}>
      <input ref={input} type="search" aria-label="会話の検索語" placeholder="会話の検索語" value={query} maxLength={200} onChange={(event) => setQuery(event.target.value)} />
      <button type="submit" className="button primary" disabled={busy || !query.trim()}><Search size={14} /> 検索</button>
    </form>
    <div className="modal-body history-search-results" aria-busy={busy}>
      {found?.results.length === 0 && <p className="muted">該当する会話はありません</p>}
      {found?.results.map((hit) => {
        const route = destination(hit)
        const row = <><strong>{hit.title || 'タスク'}</strong><small>{workspaceLabel(hit.workspace, myPc, names)}</small><span>{hit.snippet}</span></>
        return route
          ? <button type="button" className="history-hit" key={`${hit.session_id}:${hit.message}`} onClick={() => { onClose(); navigate(route) }}>{row}</button>
          : <div className="history-hit" key={`${hit.session_id}:${hit.message}`}>{row}</div>
      })}
      {next != null && <button type="button" className="button" disabled={busy} onClick={() => void search(query.trim(), next)}>さらに表示</button>}
    </div>
  </Modal>
}
