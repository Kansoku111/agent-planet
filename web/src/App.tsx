import { Component, Suspense, useEffect, useState, type ReactNode } from 'react'
import { AlertTriangle, CheckCircle2, Info, Loader2, WifiOff, X } from 'lucide-react'
import { Home } from './components/Home'
import { ProjectDialog } from './components/ProjectDialog'
import { TeamStartDialog } from './components/TeamSettings'
import { Sidebar } from './components/Sidebar'
import { ThreadView } from './components/ThreadView'
import { CodexView } from './components/CodexView'
import { AgyView } from './components/AgyView'
import { PresetView, TaskPresetDialogs } from './components/TaskPresets'
import { AgentView } from './components/AgentView'
import { FileMenuHost } from './components/FileRef'
import { lazyChunk } from './lazy-chunk'
import { useSidebarSwipe } from './sidebarSwipe'
import { ConfirmDialog } from './components/Modal'
import { act, getState, navigate, remoteHost, setState, teamChildOf, toast, useStore } from './store'

// Only used once opened: the terminal screen (xterm) and the settings dialog stay out of the first load.
const TerminalView = lazyChunk(() => import('./components/TerminalView').then((module) => ({ default: module.TerminalView })))
const SettingsDialog = lazyChunk(() => import('./components/Settings').then((module) => ({ default: module.SettingsDialog })))

/**
 * A screen that throws while drawing shows its error instead of emptying the whole window: the
 * route is kept across reloads, so a blank window would stay blank, sidebar included.
 */
class ViewBoundary extends Component<{ route: string; children: ReactNode }, { error: Error | null; route: string }> {
  state = { error: null as Error | null, route: this.props.route }

  static getDerivedStateFromError(error: Error) {
    return { error }
  }

  // Not a key: a key would remount the screens that stay mounted from one task to the next.
  static getDerivedStateFromProps(props: { route: string }, state: { route: string }) {
    return props.route === state.route ? null : { error: null, route: props.route }
  }

  render() {
    const { error } = this.state
    if (!error) return this.props.children
    return (
      <div className="main-empty">
        <p>この画面を表示できませんでした: {error.message}</p>
        <button type="button" className="button ghost" onClick={() => navigate({ view: 'home' })}>ホームへ</button>
      </div>
    )
  }
}

function useTheme() {
  const theme = useStore((state) => state.server?.settings.theme ?? 'dark')
  useEffect(() => {
    const root = document.documentElement
    if (theme === 'system') delete root.dataset.theme
    else root.dataset.theme = theme
  }, [theme])
}

/**
 * Hides the browser's right-click menu (Back, Reload, Inspect…) so the window feels like an app.
 * It stays where it does something useful: text fields (paste, spelling), selected text (copy)
 * and the terminal. Menus of our own (FileRef) call preventDefault themselves.
 */
function useContextMenu() {
  useEffect(() => {
    const onMenu = (event: MouseEvent) => {
      if (event.defaultPrevented) return
      const target = event.target instanceof Element ? event.target : null
      if (target?.closest('input, textarea, [contenteditable=""], [contenteditable="true"], .terminal-host')) return
      if (!document.getSelection()?.isCollapsed) return
      event.preventDefault()
    }
    document.addEventListener('contextmenu', onMenu)
    return () => document.removeEventListener('contextmenu', onMenu)
  }, [])
}

function useShortcuts() {
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const mod = event.ctrlKey || event.metaKey
      if (!mod || event.altKey) return
      // Claude Code has its own Ctrl shortcuts (Ctrl+B runs a command in the background).
      if (event.target instanceof Element && event.target.closest('.terminal-host')) return
      const key = event.key.toLowerCase()
      if (key === 'n' && !event.shiftKey) {
        event.preventDefault()
        navigate({ view: 'home' })
        setTimeout(() => document.querySelector<HTMLTextAreaElement>('.home-composer textarea')?.focus(), 30)
      } else if (key === 'b') {
        event.preventDefault()
        setState({ sidebarOpen: !getState().sidebarOpen })
      } else if (key === ',') {
        event.preventDefault()
        setState({ settingsOpen: getState().settingsOpen ? null : 'accounts' })
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])
}

/**
 * Damaged files: those set aside at this start, and a credential file that cannot be read (every
 * account then looks unconnected). Each stays until closed.
 */
function DamagedFileNotices() {
  const startup = useStore((state) => state.server?.app.notices)
  const accounts = useStore((state) => state.server?.accounts.error)
  const [closed, setClosed] = useState<string[]>([])
  const notices = [...(startup ?? []), ...(accounts ? [accounts] : [])]
  return notices.filter((notice) => !closed.includes(notice)).map((notice) => (
    <div key={notice} className="banner banner-notice" role="alert">
      <AlertTriangle size={14} />
      <span>{notice}</span>
      <button type="button" className="icon-button small" aria-label="お知らせを閉じる" onClick={() => setClosed((list) => [...list, notice])}>
        <X size={13} />
      </button>
    </div>
  ))
}

function Toasts() {
  const toasts = useStore((state) => state.toasts)
  return (
    <div className="toasts" role="status" aria-live="polite">
      {toasts.map((entry) => (
        <div key={entry.id} className={`toast toast-${entry.tone}`}>
          {entry.tone === 'error' ? <AlertTriangle size={15} /> : entry.tone === 'success' ? <CheckCircle2 size={15} /> : <Info size={15} />}
          <span>{entry.text}</span>
        </div>
      ))}
    </div>
  )
}

export function App() {
  useTheme()
  useShortcuts()
  useContextMenu()
  useSidebarSwipe()
  const connection = useStore((state) => state.connection)
  const ready = useStore((state) => state.server !== null)
  const route = useStore((state) => state.route)
  const sidebarOpen = useStore((state) => state.sidebarOpen)
  const settingsOpen = useStore((state) => state.settingsOpen)
  const projectDialog = useStore((state) => state.projectDialog)
  const teamStart = useStore((state) => state.teamStart)
  const restartConfirm = useStore((state) => state.restartConfirm)
  // The server restarts into the new version; the window reconnects to it.
  const updating = useStore((state) => state.server?.updates?.app?.phase === 'installing')
  const title = useStore((state) => {
    const { route } = state
    if (route.view === 'codex') return state.server?.codexTasks?.find((task) => task.id === route.id)?.title
    if (route.view === 'agy') return state.server?.agyTasks?.find((task) => task.id === route.id)?.title
    if (route.view === 'thread') return state.server?.threads.find((thread) => thread.id === route.id)?.title
    if (route.view === 'terminal') return state.server?.terminals.find((terminal) => terminal.id === route.id)?.title
    if (route.view === 'agent') return state.server && teamChildOf(state.server, route.id)?.child.title
    if (route.view === 'preset') return state.server?.taskPresets?.find((run) => run.id === route.id)?.title
    return null
  })

  useEffect(() => {
    document.title = title ? `${title} – Agent Planet` : 'Agent Planet'
  }, [title])

  if (connection === 'no-token' || connection === 'revoked') {
    return (
      <div className="splash">
        <div className="splash-card">
          <h1>Agent Planet</h1>
          {remoteHost
            ? (
              <p>
                {connection === 'revoked' ? 'このリンクは使えなくなりました。' : ''}
                PC の Agent Planet で「設定 → スマホ」を開き、表示される QR コードを読み取ってください。
              </p>
            )
            : connection === 'revoked'
              ? <p>Agent Planet が再起動したため、この URL は使えません。スタートメニューの Agent Planet から開き直してください。</p>
              : (
                <>
                  <p>このページは起動時に表示される URL から開いてください。</p>
                  <pre>npm start</pre>
                </>
              )}
        </div>
      </div>
    )
  }
  if (!ready) {
    return (
      <div className="splash">
        <div className="splash-card">
          <Loader2 size={20} className="spin" />
          <p>{connection === 'closed' ? 'サーバーに再接続しています…' : remoteHost ? 'PC の Agent Planet に接続しています…' : '起動しています…'}</p>
          {connection === 'closed' && remoteHost && <p className="muted">PC が起動していて、PC とこの端末の Tailscale がオンになっているか確認してください。</p>}
        </div>
      </div>
    )
  }

  return (
    <div className={`app ${sidebarOpen ? '' : 'sidebar-collapsed'}`}>
      {sidebarOpen && <Sidebar />}
      {/* Narrow screens show the sidebar over the page; a tap beside it closes it. */}
      {sidebarOpen && <div className="sidebar-backdrop" aria-hidden="true" onClick={() => setState({ sidebarOpen: false })} />}
      <main className="main">
        {updating
          ? <div className="banner"><Loader2 size={14} className="spin" /> Agent Planet を更新しています…</div>
          : (connection === 'closed' || connection === 'connecting') && (
            <div className="banner">
              <WifiOff size={14} /> {remoteHost ? 'PC との接続が切れました。再接続しています…' : 'サーバーとの接続が切れました。再接続しています…'}
            </div>
          )}
        <DamagedFileNotices />
        <ViewBoundary route={route.view === 'home' ? 'home' : `${route.view}:${route.id}`}>
          {route.view === 'codex' ? <CodexView key={route.id} taskId={route.id} /> : route.view === 'agy' ? <AgyView key={route.id} taskId={route.id} /> : route.view === 'thread' ? <ThreadView threadId={route.id} />
            : route.view === 'terminal' ? <Suspense fallback={null}><TerminalView key={route.id} terminalId={route.id} /></Suspense>
              : route.view === 'agent' ? <AgentView taskId={route.id} />
                : route.view === 'preset' ? <PresetView key={route.id} id={route.id} /> : <Home />}
        </ViewBoundary>
      </main>
      {settingsOpen && <Suspense fallback={null}><SettingsDialog tab={settingsOpen} /></Suspense>}
      {projectDialog && <ProjectDialog />}
      {teamStart && <TeamStartDialog key={teamStart} workspace={teamStart} />}
      {restartConfirm && (
        <ConfirmDialog
          title="ビルドして再起動"
          body={<p>実行中のタスクはいったん停止し、再起動後に自動で続きを送ります。</p>}
          confirmLabel="再起動"
          danger
          onClose={() => setState({ restartConfirm: false })}
          onConfirm={() => {
            toast('ビルドして再起動しています…')
            void act('app.restart')
          }}
        />
      )}
      <TaskPresetDialogs />
      <Toasts />
      <FileMenuHost />
    </div>
  )
}
