// App state plus the WebSocket connection to the Agent Planet server.
import { useSyncExternalStore } from 'react'
import type {
  TaskPresetSource, TaskPresetKind, AgyTaskSummary, AppState, Attachment, ClaudeAuthConfirmation, CodexPermission, CodexTaskSummary, LoginState, ModelUpdate, PermissionMode, SideChatChoice, SideChatKind, SideChatSummary, SubagentInfo, TeamSettings, TeamSummary, TerminalSummary, ThreadSummary, Turn,
} from './types'
import { Outbox, readQueues, type QueuedMessage } from './outbox'
import { RpcClient, TransportError, requestErrorMessage } from './rpc-client'
import type { RpcMethods, TypedMethod } from './rpc-methods'
import { shareTurn, withSpeed } from './turn-updates'
import { notificationRoute, notificationText, type TaskNotification } from './notification'
import { beginCreateIntent, completeCreateIntent, createIntentFingerprint } from './create-intent'
import { setDraft } from './drafts'
import { teamForTask } from './team-side-chat'
export type { QueuedMessage } from './outbox'

type Route = { view: 'codex'; id: string } | { view: 'agy'; id: string } | { view: 'home' } | { view: 'thread'; id: string } | { view: 'terminal'; id: string } | { view: 'agent'; id: string } | { view: 'preset'; id: string }
export type SettingsTab = 'accounts' | 'models' | 'localLlm' | 'customModels' | 'teams' | 'personalize' | 'skills' | 'usage' | 'general' | 'remote' | 'about'

interface Toast {
  id: number
  text: string
  tone: 'info' | 'error' | 'success'
}

export interface State {
  /** `revoked`: the server refused this page's token (a new link was made, or the app restarted). */
  connection: 'connecting' | 'open' | 'closed' | 'no-token' | 'revoked'
  server: AppState | null
  turns: Record<string, Turn[]>
  /** The turns of a team's Claude children that were opened, by their session id. */
  agentTurns: Record<string, Turn[]>
  codexTurns: Record<string, Turn[]>
  agyTurns: Record<string, Turn[]>
  codexPermissions: Record<string, CodexPermission[]>
  /** Each loaded task's subagents, oldest first. */
  subagents: Record<string, SubagentInfo[]>
  /** Whether the subagent panel shows beside a task that has subagents. */
  subagentPanel: boolean
  /** The subagent whose work the panel shows; null shows the list. */
  subagentFocus: string | null
  /** Whether a team leader shows its children beside it. */
  teamPanel: boolean
  /** The side chats opened beside tasks, by `kind:id` (server/side-chat.js). */
  sideChats: Record<string, { chat: SideChatSummary | null; turns: Turn[] }>
  /** The model picked for each side chat in this window, by `kind:id`. */
  sideChatPicks: Record<string, SideChatPick>
  /** Whether the side chat shows in place of the subagent or team panel. */
  sideChatPanel: boolean
  /** Whether 「セッションのデータ」 shows beside the task, in place of the other panels. */
  sessionDataPanel: boolean
  route: Route
  settingsOpen: SettingsTab | null
  projectDialog: boolean
  /** The folder the team start dialog (TM) is open for. */
  teamStart: string | null
  presetStart: { source: TaskPresetSource; kind: TaskPresetKind } | null
  presetRun: string | null
  /** The confirmation for "build and restart" (the open menu). */
  restartConfirm: boolean
  sidebarOpen: boolean
  toasts: Toast[]
  queued: Record<string, QueuedMessage[]>
  /** New-thread composer choices before a thread exists. */
  draft: { workspace: string | null; model: string | null; effort: string; permissionMode: PermissionMode; toolMode: 'native' | 'ptc' }
  /** This device's data saver (Settings → スマホ on a phone): pictures wait for a tap, running turns come less often. */
  dataSaver: boolean
}

const TOKEN_KEY = 'agent-desk-token'
const REMOTE_TOKEN_KEY = 'agent-desk-remote-token'
const ROUTE_KEY = 'agent-desk-route'
const SUBAGENT_PANEL_KEY = 'agent-desk-subagent-panel'
const TEAM_PANEL_KEY = 'agent-desk-team-panel'
const QUEUED_KEY = 'agent-desk-queued'
const DATA_SAVER_KEY = 'agent-desk-data-saver'

/** Opened from a phone over remote access; the PC's own window uses 127.0.0.1. */
export const remoteHost = !['127.0.0.1', 'localhost', '[::1]'].includes(location.hostname)

/** Narrow screens (phones) show the sidebar as an overlay. */
export const isNarrow = () => window.matchMedia('(max-width: 860px)').matches

/** Touch screens: Enter makes a new line, and the keyboard does not pop up on its own. */
export const isTouch = () => window.matchMedia('(pointer: coarse)').matches

function readToken(): string | null {
  const url = new URL(location.href)
  const fromUrl = url.searchParams.get('t')
  if (remoteHost) return readRemoteToken(url, fromUrl)
  if (fromUrl) {
    try {
      sessionStorage.setItem(TOKEN_KEY, fromUrl)
    } catch {
      // Kept in the address instead, so a reload can still connect.
      return fromUrl
    }
    url.searchParams.delete('t')
    url.searchParams.delete('port')
    history.replaceState(null, '', url.pathname + url.search + url.hash)
    return fromUrl
  }
  try {
    return sessionStorage.getItem(TOKEN_KEY)
  } catch {
    return null
  }
}

/**
 * A phone's token lasts until the PC makes a new link, so it stays in the
 * address: a bookmark or a home-screen icon made from this page keeps
 * working (iOS home-screen apps do not share storage with Safari).
 */
function readRemoteToken(url: URL, fromUrl: string | null) {
  if (fromUrl) {
    try {
      localStorage.setItem(REMOTE_TOKEN_KEY, fromUrl)
    } catch {}
    return fromUrl
  }
  let saved: string | null = null
  try {
    saved = localStorage.getItem(REMOTE_TOKEN_KEY)
  } catch {}
  if (saved) {
    url.searchParams.set('t', saved)
    history.replaceState(null, '', url.pathname + url.search + url.hash)
  }
  return saved
}

function forgetToken() {
  try {
    sessionStorage.removeItem(TOKEN_KEY)
    if (remoteHost) localStorage.removeItem(REMOTE_TOKEN_KEY)
  } catch {}
}

function readRoute(): Route {
  try {
    const saved = JSON.parse(sessionStorage.getItem(ROUTE_KEY) ?? 'null')
    if (['thread', 'terminal', 'agent', 'preset', 'codex', 'agy'].includes(saved?.view) && typeof saved.id === 'string') return saved
  } catch {}
  return { view: 'home' }
}

/** Follow-ups survive a reload (an app restart after an update reloads the page). */
function readQueued(): Record<string, QueuedMessage[]> {
  try {
    return readQueues(sessionStorage.getItem(QUEUED_KEY))
  } catch {}
  return {}
}

export const token = readToken()

/** The panel opens by default beside the task, but not over it on a phone. */
function readSubagentPanel() {
  if (isNarrow()) return false
  try {
    const saved = localStorage.getItem(SUBAGENT_PANEL_KEY)
    if (saved === 'open' || saved === 'closed') return saved === 'open'
  } catch {}
  return !isNarrow()
}

function readDataSaver() {
  try {
    return localStorage.getItem(DATA_SAVER_KEY) === 'on'
  } catch {}
  return false
}

function readTeamPanel() {
  if (isNarrow()) return false
  try {
    return localStorage.getItem(TEAM_PANEL_KEY) !== 'closed'
  } catch {}
  return true
}

let state: State = {
  connection: token ? 'connecting' : 'no-token',
  server: null,
  turns: {},
  agentTurns: {},
  codexTurns: {},
  agyTurns: {},
  codexPermissions: {},
  subagents: {},
  subagentPanel: readSubagentPanel(),
  subagentFocus: null,
  teamPanel: readTeamPanel(),
  sideChats: {},
  sideChatPicks: {},
  sideChatPanel: false,
  sessionDataPanel: false,
  route: readRoute(),
  settingsOpen: null,
  projectDialog: false,
  teamStart: null,
  presetStart: null,
  presetRun: null,
  restartConfirm: false,
  sidebarOpen: !isNarrow(),
  toasts: [],
  queued: readQueued(),
  // The tool mode comes from the settings with the first hello (native until the user picks PTC).
  draft: { workspace: null, model: null, effort: 'medium', permissionMode: 'workspace-write', toolMode: 'native' },
  dataSaver: readDataSaver(),
}

const listeners = new Set<() => void>()

export function getState() {
  return state
}

export function setState(patch: Partial<State> | ((current: State) => Partial<State>)) {
  const next = typeof patch === 'function' ? patch(state) : patch
  state = { ...state, ...next }
  for (const listener of listeners) listener()
}

/** Runs after every change of the state, until the returned function is called. */
export function subscribe(listener: () => void) {
  listeners.add(listener)
  return () => listeners.delete(listener)
}

export function useStore<T>(selector: (current: State) => T): T {
  return useSyncExternalStore(subscribe, () => selector(state))
}

/** The UI build this page was loaded with (learned from the first hello). */
let loadedBuild: string | null = null

function updateServer(patch: Partial<AppState>) {
  setState((current) => (current.server ? { server: { ...current.server, ...patch } } : {}))
}

// ------------------------------------------------------------------ toasts

let toastSeq = 0
export function toast(text: string, tone: Toast['tone'] = 'info') {
  const id = ++toastSeq
  setState((current) => ({ toasts: [...current.toasts, { id, text, tone }].slice(-4) }))
  setTimeout(() => setState((current) => ({ toasts: current.toasts.filter((entry) => entry.id !== id) })), tone === 'error' ? 7000 : 3500)
}

// ------------------------------------------------------------------ connection

let socket: WebSocket | null = null
let retry = 0
let retryTimer: ReturnType<typeof setTimeout> | undefined
let probing: WebSocket | null = null
/** Last `state.watch` IDs sent on the current socket, so duplicate updates are skipped. */
let watchedKey: string | null = null
const rpc = new RpcClient()

/** Most recently visited tasks kept in memory so mobile browsers do not reload the tab from memory pressure. */
const MAX_CACHED_TASKS = 4
const recentOrder: string[] = []

function touchCachedTask(id: string) {
  const index = recentOrder.indexOf(id)
  if (index >= 0) recentOrder.splice(index, 1)
  recentOrder.push(id)
}

function keepRecord<T>(record: Record<string, T>, keep: Set<string>): Record<string, T> {
  const next: Record<string, T> = {}
  for (const [key, value] of Object.entries(record)) {
    if (keep.has(key)) next[key] = value
  }
  return next
}

function keepSideChats(record: State['sideChats'], keep: Set<string>, server: AppState | null, route: Route): State['sideChats'] {
  const ids = new Set(keep)
  // A team side chat is keyed by the team's id, which is not the id of the opened task.
  if (server && route.view !== 'home' && route.view !== 'preset') {
    const team = teamForTask(server.teams, route.id)
    if (team) ids.add(team.id)
  }
  const next: State['sideChats'] = {}
  for (const [key, value] of Object.entries(record)) {
    const id = key.slice(key.indexOf(':') + 1)
    if (ids.has(id)) next[key] = value
  }
  return next
}

/** Task IDs whose detailed turn/subagent frames the current screen needs. */
function watchedIds(current: State): string[] {
  const { route } = current
  if (route.view === 'home') return []
  if (route.view === 'preset') {
    const workerId = current.server?.taskPresets?.find((entry) => entry.id === route.id)?.worker?.id
    return workerId && workerId !== route.id ? [route.id, workerId] : [route.id]
  }
  // Team side-chat turns are addressed by the team's id, which is not an opened task's id.
  const team = teamForTask(current.server?.teams, route.id)
  return team ? [route.id, team.id] : [route.id]
}

/** True while the window has been hidden (minimized, covered, a phone's app in the background)
 * for a while: it then watches nothing, so the server stops building and sending the running
 * turn, megabytes many times a second, for a screen nobody sees. */
let away = false
let awayTimer: ReturnType<typeof setTimeout> | undefined
/** Long enough that switching windows for a moment does not reload the conversation. */
const AWAY_AFTER_MS = 5_000

/** Tells the server what the screen watches. True when that changed and was sent. */
function syncWatch(): boolean {
  if (!socket || socket.readyState !== WebSocket.OPEN) return false
  const ids = away ? [] : watchedIds(state)
  // A closed subagent panel needs only the subagents' state; their items come when it opens.
  const subagentItems = state.subagentPanel
  const saver = state.dataSaver
  const key = [...ids, subagentItems, saver].join('\0')
  if (watchedKey === key) return false
  watchedKey = key
  // Older servers do not have state.watch and keep broadcasting everything; ignore that error.
  rpc.request('state.watch', { ids, subagentItems, saver }).catch(() => {})
  return true
}

/** Subagent frames come without their items while the panel is closed: opening it reads them. */
let subagentPanelWas = state.subagentPanel
subscribe(() => {
  if (state.subagentPanel === subagentPanelWas) return
  subagentPanelWas = state.subagentPanel
  if (!syncWatch() || !state.subagentPanel) return
  const { route } = state
  if (route.view === 'thread' || route.view === 'codex' || route.view === 'terminal' || route.view === 'agy') void loadSubagents(route.id)
})

/** Turns the data saver on or off on this device. */
export function setDataSaver(on: boolean) {
  setState({ dataSaver: on })
  try {
    localStorage.setItem(DATA_SAVER_KEY, on ? 'on' : 'off')
  } catch {}
  syncWatch()
}

/** Loads the screen's tasks again: their live frames were not sent while unwatched. */
function loadRoute(route: Route) {
  if (route.view === 'codex') void loadCodexTask(route.id)
  if (route.view === 'agy') void loadAgyTask(route.id)
  if (route.view === 'thread') void loadThread(route.id)
  if (route.view === 'codex' || route.view === 'terminal' || route.view === 'agy') void loadSubagents(route.id)
  else if (route.view === 'agent') void loadAgentTurns(route.id)
}

document.addEventListener('visibilitychange', () => {
  clearTimeout(awayTimer)
  if (document.hidden) {
    awayTimer = setTimeout(() => {
      away = true
      syncWatch()
    }, AWAY_AFTER_MS)
    return
  }
  if (!away) return
  away = false
  if (!syncWatch()) return
  loadRoute(state.route)
  for (const listener of reloadListeners) listener()
})

function pruneCaches(current: State, pinned: string[]): Partial<State> {
  for (const id of pinned) touchCachedTask(id)
  const keep = new Set<string>([...pinned, ...recentOrder.slice(-MAX_CACHED_TASKS)])
  return {
    turns: keepRecord(current.turns, keep),
    agentTurns: keepRecord(current.agentTurns, keep),
    codexTurns: keepRecord(current.codexTurns, keep),
    agyTurns: keepRecord(current.agyTurns, keep),
    codexPermissions: keepRecord(current.codexPermissions, keep),
    subagents: keepRecord(current.subagents, keep),
    sideChats: keepSideChats(current.sideChats, keep, current.server, current.route),
  }
}

/** Any name but those of RpcMethods, whose parameters and reply are checked instead of taken on trust. */
type Unchecked<M extends string> = M extends TypedMethod ? never : M

export function request<M extends TypedMethod>(type: M, params: RpcMethods[M]['params']): Promise<RpcMethods[M]['result']>
export function request<T = any, M extends string = string>(type: Unchecked<M>, params?: Record<string, unknown>): Promise<T>
export function request(type: string, params: object = {}): Promise<unknown> {
  return rpc.request(type, params as Record<string, unknown>)
}

/** Like `request`, but reports failures as a toast and resolves to null. */
export function act<M extends TypedMethod>(type: M, params: RpcMethods[M]['params']): Promise<RpcMethods[M]['result'] | null>
export function act<T = any, M extends string = string>(type: Unchecked<M>, params?: Record<string, unknown>, timeoutMs?: number): Promise<T | null>
export async function act(type: string, params: object = {}, timeoutMs = 0): Promise<unknown> {
  try {
    return await rpc.request(type, params as Record<string, unknown>, timeoutMs)
  } catch (error) {
    // Only probe an OPEN socket that may be half-open; do not reset backoff if already reconnecting.
    if (error instanceof TransportError && socket?.readyState === WebSocket.OPEN) void checkConnection()
    toast(requestErrorMessage(error), 'error')
    return null
  }
}

/** Like `request`, but a result the server would send again unchanged is taken from the last one (`etag`). */
export function requestCached<T>(type: string, params: Record<string, unknown>): Promise<T> {
  return rpc.requestCached<T>(type, params)
}

/** Like `act`, but a result the server would send again unchanged is taken from the last one (`etag`). */
async function actCached<T>(type: string, params: Record<string, unknown>): Promise<T | null> {
  try {
    return await rpc.requestCached<T>(type, params)
  } catch (error) {
    if (error instanceof TransportError && socket?.readyState === WebSocket.OPEN) void checkConnection()
    toast(requestErrorMessage(error), 'error')
    return null
  }
}

/** Reads on their way, each collecting the frames about it that come before its answer. */
const reads = new Set<{ about(frame: any): boolean; arrived: any[] }>()

/**
 * Puts the answer of a read into state that frames change too. The server reads and answers in
 * two steps, so a frame that came before the answer can be newer than it, and a frame about
 * something not loaded yet is dropped: the ones `about` picks are applied again on top of the
 * answer. Safe because each carries the whole of what changed.
 */
export async function loadUnderFrames<T>(read: () => Promise<T | null>, about: (frame: any) => boolean, put: (result: T) => void) {
  const pending = { about, arrived: [] as any[] }
  reads.add(pending)
  try {
    const result = await read()
    if (result === null) return
    put(result)
    for (const frame of pending.arrived) handleFrame(frame)
  } finally {
    reads.delete(pending)
  }
}

/** True when the server answers but refuses the token; false when it cannot be reached. */
async function tokenRefused() {
  try {
    const response = await fetch(`/api/auth?t=${encodeURIComponent(token ?? '')}`, { cache: 'no-store' })
    return response.status === 403
  } catch {
    return false
  }
}

export function connect() {
  if (!token || (socket && socket.readyState < WebSocket.CLOSING)) return
  clearTimeout(retryTimer)
  const protocol = location.protocol === 'https:' ? 'wss' : 'ws'
  // A phone saves mobile data: large frames come gzip-compressed (the server's WebSocket has no
  // permessage-deflate), and a running turn as what changed since the last snapshot (`delta`).
  const gzip = remoteHost && typeof DecompressionStream === 'function'
  const packing = remoteHost ? `${gzip ? '&z=gzip' : ''}&d=1` : ''
  const ws = new WebSocket(`${protocol}://${location.host}/ws?t=${encodeURIComponent(token)}${packing}`)
  ws.binaryType = 'arraybuffer'
  socket = ws
  snapshotTexts.clear()
  watchedKey = null
  rpc.attach(ws)
  let opened = false
  setState({ connection: 'connecting' })
  // A compressed frame is unpacked asynchronously, but frames are still taken in the order they
  // came: a reply must not overtake the events sent before it (the outbox relies on that).
  let unpacking = 0
  let order: Promise<void> = Promise.resolve()
  ws.onmessage = (message) => {
    if (socket !== ws) return
    const data = message.data as string | ArrayBuffer
    if (typeof data === 'string' && !unpacking) {
      takeFrame(ws, data)
      return
    }
    unpacking++
    const text = typeof data === 'string' ? data : inflate(data)
    order = order
      .then(async () => {
        let frame: string
        try {
          frame = await text
        } catch {
          // A frame that cannot be read leaves the page out of step: connect again, which reads everything.
          if (socket === ws) ws.close()
          return
        }
        // A failing frame must not stop the ones after it.
        try { takeFrame(ws, frame) } catch (error) { console.error(error) }
      })
      .finally(() => { unpacking-- })
  }
  ws.onopen = () => {
    if (socket !== ws) return
    retry = 0
    opened = true
  }
  ws.onclose = async () => {
    rpc.detach(ws)
    if (socket !== ws) return
    // Refused before opening: retrying cannot help once the token is no longer valid.
    const refused = !opened && await tokenRefused()
    if (socket !== ws) return
    if (refused) {
      forgetToken()
      setState({ connection: 'revoked' })
      return
    }
    setState({ connection: 'closed' })
    retry = Math.min(retry + 1, 6)
    retryTimer = setTimeout(connect, 400 * 2 ** retry)
  }
}

/** The text of the last snapshot under each key, for `delta` frames (crates/ad-server/src/ws.rs). */
const snapshotTexts = new Map<string, string>()
/** Twice the server's MAX_BASES: with both dropping the least recently sent first, every text it diffs against is here. */
const MAX_SNAPSHOT_TEXTS = 32

/** The snapshot a `delta` frame makes of the last one under its key; null if it does not fit. */
export function applyDelta(texts: Map<string, string>, delta: { key: string; at: number; cut: number; text: string; length: number; done: boolean }): string | null {
  const base = texts.get(delta.key) ?? ''
  if (delta.at + delta.cut > base.length) return null
  const text = base.slice(0, delta.at) + delta.text + base.slice(delta.at + delta.cut)
  if (text.length !== delta.length) return null
  texts.delete(delta.key)
  if (!delta.done) texts.set(delta.key, text)
  for (const oldest of texts.keys()) {
    if (texts.size <= MAX_SNAPSHOT_TEXTS) break
    texts.delete(oldest)
  }
  return text
}

function takeFrame(ws: WebSocket, data: string) {
  if (socket !== ws) return
  let frame
  try { frame = JSON.parse(data) } catch { return }
  if (!frame || typeof frame !== 'object') return
  if (frame.event === 'delta') {
    const text = applyDelta(snapshotTexts, frame)
    // Out of step with the server: connect again, which reads everything.
    if (text === null) ws.close()
    else takeFrame(ws, text)
    return
  }
  if (rpc.receive(frame, ws)) return
  for (const read of reads) if (read.about(frame)) read.arrived.push(frame)
  handleFrame(frame)
}

function inflate(data: ArrayBuffer): Promise<string> {
  return new Response(new Blob([data]).stream().pipeThrough(new DecompressionStream('gzip'))).text()
}

/** Suspension can leave a dead socket OPEN. Probe it before dropping pending requests. */
async function checkConnection() {
  if (!token || document.hidden) return
  const previous = socket
  if (!previous || previous.readyState >= WebSocket.CLOSING) {
    retry = 0
    connect()
    return
  }
  if (previous.readyState !== WebSocket.OPEN || probing === previous) return
  probing = previous
  try {
    await rpc.request('state.ping', {}, 5_000)
  } catch (error) {
    // An error reply (e.g. an older server) still proves the socket is alive.
    // If a close or a replacement happened already, let that connection handle retries.
    if (!(error instanceof TransportError) || socket !== previous || previous.readyState !== WebSocket.OPEN || document.hidden) return
    socket = null
    rpc.detach(previous)
    previous.close()
    retry = 0
    connect()
  } finally {
    if (probing === previous) probing = null
  }
}
document.addEventListener('visibilitychange', checkConnection)
window.addEventListener('online', checkConnection)
window.addEventListener('pageshow', (event) => { if (event.persisted) void checkConnection() })

function upsertThread(thread: ThreadSummary) {
  const server = state.server
  if (!server) return
  const threads = server.threads.filter((entry) => entry.id !== thread.id)
  threads.push(thread)
  threads.sort((a, b) => b.updatedAt - a.updatedAt)
  updateServer({ threads })
}

// A quick first turn can publish its ending before the creation reply reaches us.
function addCreatedThread(thread: ThreadSummary) {
  if (!state.server?.threads.some((entry) => entry.id === thread.id)) upsertThread(thread)
}

function handleFrame(frame: any) {
  switch (frame.event) {
    case 'hello': {
      const server = frame.state as AppState
      // A newer server took over: load its UI instead of talking to it with this one.
      if (loadedBuild && server.app.uiBuild && server.app.uiBuild !== loadedBuild) {
        window.location.reload()
        return
      }
      loadedBuild ??= server.app.uiBuild
      const draft = { ...state.draft }
      draft.workspace ??= server.settings.lastWorkspace ?? server.app.myPc ?? null
      draft.model ??= server.settings.defaultModel
      draft.effort = draft.effort || 'medium'
      // The saved default effort is read on the first hello only, like the
      // default permission mode; a reconnect keeps the choice made in this session.
      if (!state.server) {
        draft.permissionMode = server.settings.defaultPermissionMode ?? draft.permissionMode
        draft.effort = server.settings.defaultEffort || draft.effort || 'medium'
        draft.toolMode = server.settings.defaultToolMode ?? draft.toolMode
      }
      const route = (state.route.view === 'thread' && !server.threads.some((thread) => thread.id === (state.route as { id: string }).id))
        || (state.route.view === 'codex' && !(server.codexTasks ?? []).some((task) => task.id === (state.route as { id: string }).id))
        || (state.route.view === 'agy' && !(server.agyTasks ?? []).some((task) => task.id === (state.route as { id: string }).id))
        || (state.route.view === 'terminal' && !server.terminals.some((terminal) => terminal.id === (state.route as { id: string }).id))
        || (state.route.view === 'agent' && !teamChildOf(server, state.route.id))
        || (state.route.view === 'preset' && !(server.taskPresets ?? []).some((run) => run.id === (state.route as { id: string }).id))
        ? { view: 'home' as const }
        : state.route
      // Keep the active screen's loaded turns visible while fresh data is fetched in the
      // background so a brief phone reconnect does not flash "読み込み中…" like a restart.
      const keep = new Set<string>(watchedIds({ ...state, server, route }))
      setState((current) => ({
        server,
        connection: 'open',
        draft,
        route,
        turns: keepRecord(current.turns, keep),
        agentTurns: keepRecord(current.agentTurns, keep),
        codexTurns: keepRecord(current.codexTurns, keep),
        agyTurns: keepRecord(current.agyTurns, keep),
        codexPermissions: keepRecord(current.codexPermissions, keep),
        subagents: keepRecord(current.subagents, keep),
        sideChats: keepSideChats(current.sideChats, keep, server, route),
      }))
      syncWatch()
      for (const threadId of Object.keys(state.queued)) {
        if (!server.threads.some((thread) => thread.id === threadId)) forgetQueued(threadId)
      }
      // A turn may have ended while the connection was down, so its `thread` event was missed.
      flushQueues()
      loadRoute(route)
      announceNewModels(server.modelUpdate)
      for (const listener of reloadListeners) listener()
      for (const listener of helloListeners) listener()
      break
    }
    case 'codexTask':
      upsertCodexTask(frame.task)
      if (state.route.view === 'codex' && state.route.id === frame.task.id) void loadCodexPermissions(frame.task.id)
      break
    case 'codexTaskRemoved':
      updateServer({ codexTasks: (state.server?.codexTasks ?? []).filter((task) => task.id !== frame.taskId) })
      if (state.route.view === 'codex' && state.route.id === frame.taskId) navigate({ view: 'home' })
      break
    case 'agyTask':
      upsertAgyTask(frame.task)
      break
    case 'agyTaskRemoved':
      updateServer({ agyTasks: (state.server?.agyTasks ?? []).filter((task) => task.id !== frame.taskId) })
      if (state.route.view === 'agy' && state.route.id === frame.taskId) navigate({ view: 'home' })
      break
    case 'agyTurn': {
      const turns = state.agyTurns[frame.taskId]
      if (!turns) break
      const index = turns.findIndex((turn) => turn.id === frame.turn.id)
      const turn = shareTurn(turns[index], frame.turn)
      if (index >= 0 && turn === turns[index]) break
      const next = index >= 0 ? turns.map((entry, i) => i === index ? turn : entry) : [...turns, turn]
      setState({ agyTurns: { ...state.agyTurns, [frame.taskId]: next } })
      break
    }
    case 'codexTurnSpeed': {
      const next = withSpeed(state.codexTurns[frame.taskId], frame.turnId, frame.speed)
      if (next) setState({ codexTurns: { ...state.codexTurns, [frame.taskId]: next } })
      break
    }
    case 'codexTurn': {
      const turns = state.codexTurns[frame.taskId]
      if (!turns) break
      const index = turns.findIndex((turn) => turn.id === frame.turn.id)
      const turn = shareTurn(turns[index], frame.turn)
      if (index >= 0 && turn === turns[index]) break
      const next = index >= 0 ? turns.map((entry, i) => i === index ? turn : entry) : [...turns, turn]
      setState({ codexTurns: { ...state.codexTurns, [frame.taskId]: next } })
      break
    }
    case 'terminal':
      upsertTerminal(frame.terminal)
      break
    case 'terminalRemoved': {
      const server = state.server
      if (!server) break
      updateServer({ terminals: server.terminals.filter((terminal) => terminal.id !== frame.terminalId) })
      if (state.route.view === 'terminal' && state.route.id === frame.terminalId) navigate({ view: 'home' })
      break
    }
    case 'handoffs':
      updateServer({ handoffs: frame.handoffs })
      break
    case 'taskPreset': {
      const runs = state.server?.taskPresets ?? []
      updateServer({ taskPresets: [...runs.filter((run) => run.id !== frame.run.id), frame.run] })
      if (state.route.view === 'preset' && state.route.id === frame.run.id) syncWatch()
      break
    }
    case 'team':
      upsertTeam(frame.team)
      break
    case 'teamRemoved': {
      const server = state.server
      if (server) updateServer({ teams: (server.teams ?? []).filter((team) => team.id !== frame.teamId) })
      if (state.route.view === 'agent' && state.server && !teamChildOf(state.server, state.route.id)) navigate({ view: 'home' })
      break
    }
    case 'agentTurn': {
      const turns = state.agentTurns[frame.id]
      if (!turns) break
      const index = turns.findIndex((turn) => turn.id === frame.turn.id)
      const turn = shareTurn(turns[index], frame.turn)
      if (index >= 0 && turn === turns[index]) break
      const next = index >= 0 ? turns.map((entry, i) => (i === index ? turn : entry)) : [...turns, turn]
      setState({ agentTurns: { ...state.agentTurns, [frame.id]: next } })
      break
    }
    case 'sideChat': {
      const key = `${frame.kind}:${frame.id}`
      const current = state.sideChats[key]
      if (!current) break
      setState({ sideChats: { ...state.sideChats, [key]: { chat: frame.chat, turns: frame.chat ? current.turns : [] } } })
      break
    }
    case 'sideChatTurn': {
      const key = `${frame.kind}:${frame.id}`
      const current = state.sideChats[key]
      if (!current) break
      const index = current.turns.findIndex((turn) => turn.id === frame.turn.id)
      const turn = shareTurn(current.turns[index], frame.turn)
      if (index >= 0 && turn === current.turns[index]) break
      const turns = index >= 0 ? current.turns.map((entry, i) => (i === index ? turn : entry)) : [...current.turns, turn]
      setState({ sideChats: { ...state.sideChats, [key]: { ...current, turns } } })
      break
    }
    case 'agentTurnSpeed': {
      const next = withSpeed(state.agentTurns[frame.id], frame.turnId, frame.speed)
      if (next) setState({ agentTurns: { ...state.agentTurns, [frame.id]: next } })
      break
    }
    case 'turnSpeed': {
      const next = withSpeed(state.turns[frame.threadId], frame.turnId, frame.speed)
      if (next) setState({ turns: { ...state.turns, [frame.threadId]: next } })
      break
    }
    case 'termData':
    case 'termReset':
    case 'termSize':
      terminalSinks.get(frame.terminalId)?.(frame)
      break
    case 'termConversation':
      for (const listener of conversationListeners.get(frame.terminalId) ?? []) listener()
      break
    case 'thread':
      upsertThread(frame.thread)
      maybeFlushQueue(frame.thread)
      break
    case 'removed': {
      const server = state.server
      if (!server) break
      updateServer({ threads: server.threads.filter((thread) => thread.id !== frame.threadId) })
      forgetQueued(frame.threadId)
      if (state.route.view === 'thread' && state.route.id === frame.threadId) navigate({ view: 'home' })
      break
    }
    case 'turn': {
      const turns = state.turns[frame.threadId]
      if (!turns) break
      const index = turns.findIndex((turn) => turn.id === frame.turn.id)
      const turn = shareTurn(turns[index], frame.turn)
      if (index >= 0 && turn === turns[index]) break
      const next = index >= 0 ? turns.map((entry, i) => (i === index ? turn : entry)) : [...turns, turn]
      setState({ turns: { ...state.turns, [frame.threadId]: next } })
      break
    }
    case 'subagent': {
      // Only tasks whose list was loaded; another task loads its whole list when opened.
      const list = state.subagents[frame.threadId]
      if (!list) break
      const { itemsOmitted, ...sent } = frame.subagent as SubagentInfo & { itemsOmitted?: boolean }
      // Without its items while the panel is closed: the ones held stay until it opens and reads them.
      const subagent = itemsOmitted ? { ...sent, items: list.find((entry) => entry.id === sent.id)?.items ?? [] } : sent
      const next = list.some((entry) => entry.id === subagent.id)
        ? list.map((entry) => (entry.id === subagent.id ? subagent : entry))
        : [...list, subagent]
      setState({ subagents: { ...state.subagents, [frame.threadId]: next } })
      break
    }
    case 'codexModels':
      updateServer({ codexModels: frame.models })
      break
    case 'agyModels':
      updateServer({ agyModels: frame.models, agyStatus: frame.status, agyVersion: frame.version })
      break
    case 'catalog':
      updateServer({ catalog: frame.catalog })
      break
    case 'accounts':
      updateServer({ accounts: frame.accounts })
      break
    case 'chatgptUsage':
      updateServer({ chatgptUsage: frame.usage })
      break
    case 'claudeLimits':
      updateServer({ claudeLimits: frame.limits })
      break
    case 'usage':
      updateServer({ usage: frame.usage })
      break
    case 'settings':
      updateServer({ settings: frame.settings })
      break
    case 'runtime':
      updateServer({ runtime: frame.runtime })
      break
    case 'remoteAccess':
      updateServer({ remoteAccess: frame.remoteAccess })
      break
    case 'updates':
      updateServer({ updates: frame.updates })
      break
    case 'modelUpdate':
      updateServer({ modelUpdate: frame.modelUpdate })
      announceNewModels(frame.modelUpdate)
      break
    case 'login': {
      const login = frame.login as LoginState
      updateServer({ login })
      if (login.phase === 'done') toast('ChatGPT にサインインしました', 'success')
      break
    }
    case 'codexLogin': {
      const codexLogin = frame.codexLogin as LoginState
      updateServer({ codexLogin })
      if (codexLogin.phase === 'done') toast('Codex（GP・画像生成）にサインインしました', 'success')
      break
    }
    case 'notify':
      notify(frame)
      break
  }
}

/** Tells about newly added models once per browser, also when they arrived while no window was open. */
const MODELS_SEEN_KEY = 'agent-desk-models-seen'
function announceNewModels(update: ModelUpdate | undefined) {
  const added = update?.lastAdded
  if (!added?.models.length || Date.now() - added.at > 7 * 24 * 60 * 60 * 1000) return
  let seen: string | null = null
  try {
    seen = localStorage.getItem(MODELS_SEEN_KEY)
  } catch {}
  if (seen === String(added.at)) return
  try {
    localStorage.setItem(MODELS_SEEN_KEY, String(added.at))
  } catch {}
  const names = added.models.map((model) => model.name).join('、')
  const busy = state.server?.threads.some((thread) => thread.status === 'running')
  toast(`新しいモデルを追加しました: ${names}${busy ? '（作業中のタスクが終わるとモデルの一覧に出ます）' : ''}`, 'success')
}

function notify(frame: TaskNotification) {
  const route = notificationRoute(frame)
  const viewing = state.route.view === route.view && state.route.id === route.id && !document.hidden
  if (viewing) return
  const text = notificationText(frame)
  if (document.hidden && state.server?.settings.notifications && 'Notification' in window && Notification.permission === 'granted') {
    const notification = new Notification('Agent Planet', { body: text, tag: route.id })
    notification.onclick = () => {
      window.focus()
      navigate(route)
    }
  }
  if (!document.hidden) toast(text, frame.status === 'error' ? 'error' : 'info')
}

// ------------------------------------------------------------------ Codex tasks

export function upsertCodexTask(task: CodexTaskSummary) {
  if (!state.server) return
  updateServer({ codexTasks: [...(state.server.codexTasks ?? []).filter((entry) => entry.id !== task.id), task].sort((a, b) => b.updatedAt - a.updatedAt) })
}

export async function loadCodexPermissions(taskId: string) {
  const result = await act<{ permissions: CodexPermission[] }>('codex.task.permissions', { taskId })
  if (result) setState((current) => ({ codexPermissions: { ...current.codexPermissions, [taskId]: result.permissions } }))
}

export async function loadCodexTask(taskId: string) {
  // Turns that arrive while the answer is on its way show at once.
  setState((current) => ({ codexTurns: { ...current.codexTurns, [taskId]: current.codexTurns[taskId] ?? [] } }))
  await loadUnderFrames(
    () => actCached<{ task: CodexTaskSummary; turns: Turn[]; permissions: CodexPermission[] }>('codex.task.get', { taskId }),
    (frame) => (frame.event === 'codexTask' && frame.task.id === taskId)
      || (['codexTurn', 'codexTurnSpeed', 'codexTaskRemoved'].includes(frame.event) && frame.taskId === taskId),
    (result) => {
      const currentTask = state.server?.codexTasks?.find((task) => task.id === taskId)
      if (!currentTask || currentTask.updatedAt <= result.task.updatedAt) upsertCodexTask(result.task)
      setState((current) => ({ codexTurns: { ...current.codexTurns, [taskId]: result.turns }, codexPermissions: { ...current.codexPermissions, [taskId]: result.permissions } }))
    },
  )
}

const CREATE_TIMEOUT_MS = 30_000

/** `text` goes into the new task's message field, unsent. Answers the task's id. */
export async function startCodexTask(workspace: string, custom?: string, text?: string) {
  if (!state.server?.accounts.codex?.signedIn) {
    toast('GPを使うには設定でCodexにサインインしてください')
    setState({ settingsOpen: 'accounts', ...(isNarrow() ? { sidebarOpen: false } : {}) })
    return false
  }
  const result = await act<{ task: CodexTaskSummary }>('codex.task.create', { workspace, custom })
  if (!result) return false
  upsertCodexTask(result.task)
  if (text) setDraft(`codex:${result.task.id}`, text)
  navigate({ view: 'codex', id: result.task.id })
  return result.task.id
}

// ------------------------------------------------------------------ AGY tasks

export function upsertAgyTask(task: AgyTaskSummary) {
  if (!state.server) return
  updateServer({ agyTasks: [...(state.server.agyTasks ?? []).filter((entry) => entry.id !== task.id), task].sort((a, b) => b.updatedAt - a.updatedAt) })
}

export async function loadAgyTask(taskId: string) {
  setState((current) => ({ agyTurns: { ...current.agyTurns, [taskId]: current.agyTurns[taskId] ?? [] } }))
  await loadUnderFrames(
    () => actCached<{ task: AgyTaskSummary; turns: Turn[] }>('agy.task.get', { taskId }),
    (frame) => (frame.event === 'agyTask' && frame.task.id === taskId)
      || (['agyTurn', 'agyTaskRemoved'].includes(frame.event) && frame.taskId === taskId),
    (result) => {
      const currentTask = state.server?.agyTasks?.find((task) => task.id === taskId)
      if (!currentTask || currentTask.updatedAt <= result.task.updatedAt) upsertAgyTask(result.task)
      setState((current) => ({ agyTurns: { ...current.agyTurns, [taskId]: result.turns } }))
    },
  )
}

/** `text` goes into the new task's message field, unsent. Answers the task's id. */
export async function startAgyTask(workspace: string, custom?: string, text?: string) {
  const status = state.server?.agyStatus
  if (status !== 'ready' && status !== 'failed') {
    toast(status === 'loading' ? 'agy を確認しています' : 'Antigravity の agy が見つかりません', 'error')
    return false
  }
  const result = await act<{ task: AgyTaskSummary }>('agy.task.create', { workspace, custom })
  if (!result) return false
  upsertAgyTask(result.task)
  if (text) setDraft(`agy:${result.task.id}`, text)
  navigate({ view: 'agy', id: result.task.id })
  return result.task.id
}

// ------------------------------------------------------------------ Claude Code tasks

/**
 * What an open terminal receives: output, a new start of Claude Code (clear the
 * screen), or the size another window or the phone gave the terminal.
 */
type TerminalFrame =
  | { event: 'termData'; data: string }
  | { event: 'termReset' }
  | { event: 'termSize'; size: { cols: number; rows: number } }

const terminalSinks = new Map<string, (frame: TerminalFrame) => void>()
const conversationListeners = new Map<string, Set<() => void>>()
const helloListeners = new Set<() => void>()
const reloadListeners = new Set<() => void>()

/** Receives one task's terminal output until the returned function is called. */
export function onTerminalData(id: string, sink: (frame: TerminalFrame) => void) {
  terminalSinks.set(id, sink)
  return () => {
    if (terminalSinks.get(id) === sink) terminalSinks.delete(id)
  }
}

/** Runs when the server sees the task's conversation file change (only for chats that read it with `watch`). */
export function onTerminalConversation(id: string, listener: () => void) {
  let set = conversationListeners.get(id)
  if (!set) conversationListeners.set(id, (set = new Set()))
  set.add(listener)
  return () => {
    set.delete(listener)
    if (!set.size && conversationListeners.get(id) === set) conversationListeners.delete(id)
  }
}

/** Runs when the screen may have missed live frames: after every (re)connection, and when the
 * window comes back after being hidden for a while (it watched nothing meanwhile). */
export function onReload(listener: () => void) {
  reloadListeners.add(listener)
  return () => {
    reloadListeners.delete(listener)
  }
}

/** Runs after every (re)connection, once the server's state arrived: open terminals attach again. */
export function onHello(listener: () => void) {
  helloListeners.add(listener)
  return () => {
    helloListeners.delete(listener)
  }
}

function upsertTerminal(terminal: TerminalSummary) {
  const server = state.server
  if (!server) return
  const terminals = server.terminals.filter((entry) => entry.id !== terminal.id)
  terminals.push(terminal)
  terminals.sort((a, b) => b.updatedAt - a.updatedAt)
  updateServer({ terminals })
}

/** Opens the task a custom model another harness leads runs as, in the new task's folder. */
export function startCustomTask(custom: string, harness: 'app' | 'claude' | 'codex' | 'agy') {
  const workspace = state.draft.workspace ?? state.server?.app.myPc
  if (!workspace) return
  if (harness === 'claude') void startTerminal(workspace, custom)
  else if (harness === 'codex') void startCodexTask(workspace, custom)
  else if (harness === 'agy') void startAgyTask(workspace, custom)
}

/** Starts Claude Code in a project (or My PC) and shows it; `text` goes into its message field, unsent. Answers the task's id. */
export async function startTerminal(workspace: string, custom?: string, text?: string) {
  const result = await act<{ terminal: TerminalSummary }>('terminal.create', { workspace, custom })
  if (!result) return false
  upsertTerminal(result.terminal)
  if (text) setDraft(`terminal:${result.terminal.id}`, text)
  navigate({ view: 'terminal', id: result.terminal.id })
  return result.terminal.id
}

// ------------------------------------------------------------------ agent teams

function upsertTeam(team: TeamSummary) {
  const server = state.server
  if (!server) return
  const previous = server.teams?.find((entry) => entry.id === team.id)
  const route = state.route
  const removedChild = previous?.children.find((child) => child.kind === route.view && child.taskId === route.id
    && !team.children.some((entry) => entry.id === child.id))
  updateServer({ teams: [...(server.teams ?? []).filter((entry) => entry.id !== team.id), team] })
  if (removedChild || (previous && previous.leaderId !== team.leaderId && route.view === previous.leaderKind && route.id === previous.leaderId)) navigate({ view: team.leaderKind, id: team.leaderId })
}

/** Starts a team in the folder with the choices of the start dialog; its leader (Claude Code or GPT) opens. */
export async function startTeam(workspace: string, choices: TeamSettings, authConfirmation?: ClaudeAuthConfirmation) {
  const result = await act<CreatedTask & { team: TeamSummary }>('team.create', { workspace, choices, authConfirmation })
  if (!result) return false
  upsertTeam(result.team)
  openCreatedTask(result)
  return true
}

export type CreatedTask = { terminal?: TerminalSummary; thread?: ThreadSummary; codex?: CodexTaskSummary; agy?: AgyTaskSummary }

export function openCreatedTask(result: CreatedTask) {
  if (result.agy) {
    upsertAgyTask(result.agy)
    navigate({ view: 'agy', id: result.agy.id })
  } else if (result.codex) {
    upsertCodexTask(result.codex)
    navigate({ view: 'codex', id: result.codex.id })
  } else if (result.thread) {
    addCreatedThread(result.thread)
    navigate({ view: 'thread', id: result.thread.id })
  } else if (result.terminal) {
    upsertTerminal(result.terminal)
    navigate({ view: 'terminal', id: result.terminal.id })
  }
}

/** Shows or hides the team panel beside a leader or child, and remembers the choice. Opening it
 * puts away the side chat and 「セッションのデータ」 for this window only. */
export function setTeamPanel(open: boolean) {
  setState({ teamPanel: open, ...(open ? { sideChatPanel: false, sessionDataPanel: false } : {}) })
  try {
    localStorage.setItem(TEAM_PANEL_KEY, open ? 'open' : 'closed')
  } catch {}
}

/** The task of a team's child: its Rpi task, or the view of its headless Claude Code. */
export function openTeamChild(child: { kind: 'thread' | 'agent' | 'codex'; taskId: string | null }) {
  if (child.taskId) navigate({ view: child.kind, id: child.taskId })
}

/** The team and child a Claude child's session belongs to. */
export function teamChildOf(server: AppState, taskId: string) {
  for (const team of server.teams ?? []) {
    const child = team.children.find((entry) => entry.kind === 'agent' && entry.taskId === taskId)
    if (child) return { team, child }
  }
  return null
}

/** The frames that change a Claude child's turns. */
export const aboutAgentTurns = (id: string) => (frame: any) => (frame.event === 'agentTurn' || frame.event === 'agentTurnSpeed') && frame.id === id

export async function loadAgentTurns(taskId: string) {
  await loadUnderFrames(
    () => actCached<{ turns: Turn[] }>('team.childTurns', { taskId }),
    aboutAgentTurns(taskId),
    (result) => setState((current) => ({ agentTurns: { ...current.agentTurns, [taskId]: result.turns } })),
  )
}

// ------------------------------------------------------------------ navigation and threads

export function navigate(route: Route) {
  // On a phone the sidebar covers the page; choosing where to go closes it.
  const nextIds = watchedIds({ ...state, route })
  setState((current) => ({
    ...pruneCaches(current, nextIds),
    route,
    ...(isNarrow() ? { sidebarOpen: false } : {}),
  }))
  syncWatch()
  try {
    sessionStorage.setItem(ROUTE_KEY, JSON.stringify(route))
  } catch {}
  // Always refresh the opened task (without clearing its cached view) because unwatched tasks do
  // not stream live turn frames while closed.
  loadRoute(route)
}

export async function loadThread(id: string) {
  await loadUnderFrames(
    () => actCached<{ turns: Turn[] }>('thread.get', { threadId: id }),
    (frame) => (frame.event === 'turn' || frame.event === 'turnSpeed') && frame.threadId === id,
    (result) => setState((current) => ({ turns: { ...current.turns, [id]: result.turns } })),
  )
  void loadSubagents(id)
}

export async function loadSubagents(id: string) {
  await loadUnderFrames(
    // Quietly: the panel is extra, and a task without a session has no subagents.
    () => rpc.requestCached<{ subagents: SubagentInfo[] }>('subagents.list', { threadId: id }).catch(() => null),
    (frame) => frame.event === 'subagent' && frame.threadId === id,
    (result) => setState((current) => ({ subagents: { ...current.subagents, [id]: result.subagents } })),
  )
}

/** Shows or hides the subagent panel, and remembers the choice. */
export function setSubagentPanel(open: boolean, focus: string | null = getState().subagentFocus) {
  setState({ subagentPanel: open, subagentFocus: focus, ...(open ? { sideChatPanel: false, sessionDataPanel: false } : {}) })
  try {
    localStorage.setItem(SUBAGENT_PANEL_KEY, open ? 'open' : 'closed')
  } catch {}
}

export function attachmentUrl(file: string) {
  return `/attachments/${file}?t=${encodeURIComponent(token ?? '')}`
}

function wire(images: Attachment[]) {
  return images.map(({ file, mimeType, name }) => ({ file, mimeType, name }))
}

export async function startThread(text: string, images: Attachment[]) {
  const { draft } = state
  if (!draft.workspace) {
    toast('ワークスペースを選択してください', 'error')
    return false
  }
  const params = {
    workspace: draft.workspace,
    model: draft.model,
    effort: draft.effort,
    permissionMode: draft.permissionMode,
    toolMode: draft.toolMode,
    text,
    images: wire(images),
  }
  let intent: ReturnType<typeof beginCreateIntent>
  try {
    intent = beginCreateIntent(createIntentFingerprint(params))
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), 'error')
    return false
  }
  const result = await act<{ thread: ThreadSummary; removed?: boolean }>('thread.create', { ...params, createId: intent.id }, CREATE_TIMEOUT_MS)
  if (!result) return false
  try { completeCreateIntent(intent.id) } catch (error) {
    // The server receipt still prevents a duplicate if storage cannot be cleared.
    toast(error instanceof Error ? error.message : String(error), 'error')
  }
  // The create was accepted before this task was deleted: the receipt ends the retry
  // (the same text gets a new key next time), but nothing may open or return on screen.
  if (result.removed) {
    toast('作成されたタスクはすでに削除されています', 'info')
    return true
  }
  addCreatedThread(result.thread)
  setState((current) => ({ turns: { ...current.turns, [result.thread.id]: current.turns[result.thread.id] ?? [] } }))
  navigate({ view: 'thread', id: result.thread.id })
  return true
}

const outbox = new Outbox({
  initial: state.queued,
  persist: (queued) => {
    try { sessionStorage.setItem(QUEUED_KEY, JSON.stringify(queued)) } catch {
      throw new Error('送信待ちのメッセージを保存できません。ブラウザの空き容量・ストレージ設定を確認してください')
    }
  },
  changed: (queued) => setState({ queued }),
  request: (type, params) => rpc.request(type, params, 30_000),
  thread: (id) => state.server?.threads.find((thread) => thread.id === id),
  ready: () => state.connection === 'open',
  report: (message) => toast(message, 'error'),
})

export async function sendMessage(threadId: string, text: string, images: Attachment[]) {
  const thread = state.server?.threads.find((entry) => entry.id === threadId)
  if (!thread) return false
  try {
    // Keep the composer text unless the durable outbox accepted it. A manual
    // message after a failed turn starts recovery before its old follow-ups.
    outbox.enqueue(threadId, text, images, thread.status === 'error')
    void outbox.flush(threadId, thread.status === 'error')
    return true
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), 'error')
    return false
  }
}

export async function steerQueued(threadId: string, index: number) {
  const message = state.queued[threadId]?.[index]
  if (message) await outbox.steer(threadId, message.id)
}

export async function retryQueued(threadId: string, index: number) {
  const message = state.queued[threadId]?.[index]
  if (message) await outbox.retry(threadId, message.id)
}

/** Steers a follow-up the server keeps into the running turn. */
export async function steerServerQueued(threadId: string, messageId: string) {
  await act('thread.steerQueued', { threadId, messageId })
}

/** Tries again a follow-up whose turn the server could not start. */
export async function retryServerQueued(threadId: string, messageId: string) {
  await act('thread.retryQueued', { threadId, messageId })
}

/** Removes a follow-up the server keeps (it stays on hold if removing it fails). */
export async function removeServerQueued(threadId: string, messageId: string) {
  await act('thread.dropQueued', { threadId, messageId })
}

export function removeQueued(threadId: string, index: number) {
  const message = state.queued[threadId]?.[index]
  if (!message) return
  if (message.phase === 'uncertain' && !window.confirm('送信済みの可能性があります。この一覧から外しても、エージェントへの依頼は取り消されません。一覧から外しますか？')) return
  try { outbox.remove(threadId, message.id) } catch (error) {
    toast(error instanceof Error ? error.message : String(error), 'error')
  }
}

function forgetQueued(threadId: string) {
  try { outbox.forget(threadId) } catch (error) {
    toast(error instanceof Error ? error.message : String(error), 'error')
  }
}

function flushQueues() {
  for (const thread of state.server?.threads ?? []) maybeFlushQueue(thread)
}

function maybeFlushQueue(thread: ThreadSummary) {
  void outbox.flush(thread.id)
}

const IMAGE_MIME_TYPES = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp'])

/** Whether the model sees this attachment as a picture (other files reach it as a path). */
export function isImageAttachment(attachment: { mimeType: string; file: string }) {
  return IMAGE_MIME_TYPES.has(attachment.mimeType) && !attachment.file.includes('/')
}

export async function uploadAttachment(file: File): Promise<Attachment | null> {
  const label = file.name || 'ファイル'
  if (file.size > 10 * 1024 * 1024) {
    toast(`${label}: ファイルは 10MB 以下にしてください`, 'error')
    return null
  }
  let data: string
  try {
    data = await new Promise<string>((resolve, reject) => {
      const reader = new FileReader()
      reader.onload = () => resolve(String(reader.result).split(',')[1] ?? '')
      reader.onerror = () => reject(reader.error)
      reader.readAsDataURL(file)
    })
  } catch {
    // A dropped folder arrives as a File that cannot be read.
    toast(`${label} を読み込めませんでした（フォルダーは添付できません）`, 'error')
    return null
  }
  const saved = await act<{ file: string; mimeType: string; name: string }>('attachment.add', {
    name: file.name || (IMAGE_MIME_TYPES.has(file.type) ? 'image' : 'file'),
    mimeType: file.type,
    data,
  })
  if (!saved) return null
  return { ...saved, previewUrl: isImageAttachment(saved) ? attachmentUrl(saved.file) : '' }
}

export function openExternal(url: string) {
  // A phone opens links itself; the PC's window asks the server to use the PC's browser.
  if (state.server?.app.remote) window.open(url, '_blank', 'noopener,noreferrer')
  else void act('system.openUrl', { url })
}

/** Whether this page is a phone using remote access (PC-only actions are hidden). */
export function useRemote() {
  return useStore((current) => current.server?.app.remote ?? remoteHost)
}

// ------------------------------------------------------------------ side chats

/** Shows or hides the side chat; while open it takes the place of the subagent or team panel.
 * The team panel's remembered choice is kept, so closing returns to it when it was open. */
export function setSideChatPanel(open: boolean) {
  setState(open ? { sideChatPanel: true, subagentPanel: false, sessionDataPanel: false } : { sideChatPanel: false })
}

/**
 * Shows or hides 「セッションのデータ」. It closes the other panels for this window only: their
 * saved choice stays, so the next start shows them as before.
 */
export function setSessionDataPanel(open: boolean) {
  setState(open ? { sessionDataPanel: true, sideChatPanel: false, subagentPanel: false, teamPanel: false } : { sessionDataPanel: false })
}

export interface SideChatPick {
  choice: SideChatChoice
  /** No question has taken it to the side chat yet. */
  pending: boolean
}

/** Also saved at once, so the next new side chat on this kind of task starts on it, whether
 * or not a question takes it anywhere. */
export function pickSideChatModel(kind: SideChatKind, key: string, choice: SideChatChoice) {
  setState((current) => ({ sideChatPicks: { ...current.sideChatPicks, [key]: { choice, pending: true } } }))
  void act('settings.update', { patch: { sideChatChoices: { [kind]: { model: choice.model, effort: choice.effort } } } })
}

/** A question took `pick` to the side chat. One made while it was on its way still waits. */
export function sideChatPickSent(key: string, pick: SideChatPick) {
  setState((current) => current.sideChatPicks[key] === pick
    ? { sideChatPicks: { ...current.sideChatPicks, [key]: { ...pick, pending: false } } }
    : {})
}

export async function loadSideChat(kind: SideChatKind, id: string) {
  await loadUnderFrames(
    // Not `id`: that is the request's own number (rpc-client.ts).
    () => actCached<{ chat: SideChatSummary | null; turns: Turn[] }>('sideChat.get', { kind, taskId: id }),
    (frame) => (frame.event === 'sideChat' || frame.event === 'sideChatTurn') && frame.kind === kind && frame.id === id,
    (result) => setState((current) => ({ sideChats: { ...current.sideChats, [`${kind}:${id}`]: { chat: result.chat, turns: result.turns } } })),
  )
}
