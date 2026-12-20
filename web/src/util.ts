// Formatting helpers and the Codex-style one-line summaries of tool calls.
import { diffLines } from 'diff'
import type { Catalog, PermissionMode, ToolItem, Turn } from './types'

export function basename(target: string | null | undefined) {
  if (!target) return ''
  const parts = target.replace(/[\\/]+$/, '').split(/[\\/]/)
  return parts.at(-1) || target
}

/** Shows a path relative to the workspace when it lives inside it. */
function relativePath(target: string, workspace?: string | null) {
  if (!workspace) return target
  const norm = (value: string) => value.replace(/\\/g, '/').replace(/\/+$/, '')
  const base = norm(workspace)
  const file = norm(target)
  if (file.toLowerCase().startsWith(`${base.toLowerCase()}/`)) return file.slice(base.length + 1)
  return target
}

export function relativeTime(timestamp: number, now = Date.now()) {
  const diff = Math.max(0, now - timestamp)
  const minute = 60_000
  const hour = 60 * minute
  const day = 24 * hour
  if (diff < minute) return 'たった今'
  if (diff < hour) return `${Math.floor(diff / minute)}分前`
  if (diff < day) return `${Math.floor(diff / hour)}時間前`
  if (diff < 2 * day) return '昨日'
  if (diff < 7 * day) return `${Math.floor(diff / day)}日前`
  const date = new Date(timestamp)
  return `${date.getMonth() + 1}/${date.getDate()}`
}

export function duration(ms: number) {
  const seconds = Math.max(0, Math.round(ms / 1000))
  if (seconds < 60) return `${seconds}秒`
  const minutes = Math.floor(seconds / 60)
  const rest = seconds % 60
  if (minutes < 60) return `${minutes}分${rest ? ` ${String(rest).padStart(2, '0')}秒` : ''}`
  return `${Math.floor(minutes / 60)}時間 ${minutes % 60}分`
}

export function formatTokens(value: number) {
  if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(1)}M`
  if (value >= 1000) return `${Math.round(value / 1000)}k`
  return String(value)
}

/** When a limit window resets, relative and absolute (「3日後（10/15 23:15）」). */
export function resetLabel(at: number | null, now = Date.now()) {
  if (!at) return ''
  const minutes = Math.max(0, Math.round((at - now) / 60_000))
  const relative = minutes < 60 ? `${minutes}分後` : minutes < 48 * 60 ? `${Math.round(minutes / 60)}時間後` : `${Math.round(minutes / 1440)}日後`
  const date = new Date(at)
  const absolute = `${date.getMonth() + 1}/${date.getDate()} ${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`
  return `${relative}（${absolute}）`
}

/** Remove the provider prefix without truncating a model's own slash. */
export function usageModelId(key: string) {
  const separator = key.indexOf('/')
  const id = separator < 0 ? key : key.slice(separator + 1)
  return key.startsWith('local-llm/') ? id.replace(/^@[a-f0-9]{32}:/, '') : id
}

/** Precise token counts for tooltips (12,345). */
export function formatTokensExact(value: number) {
  return value.toLocaleString('en-US')
}

/** A USD amount with enough digits to tell small turns apart. */
export function formatUsd(value: number) {
  if (value >= 1) return `$${value.toFixed(2)}`
  if (value >= 0.1) return `$${value.toFixed(3)}`
  return `$${value.toFixed(4)}`
}

export const PERMISSION_INFO: Record<PermissionMode, { label: string; description: string }> = {
  'read-only': {
    label: '読み取り専用',
    description: 'ファイルの読み取りのみ。変更やコマンドの書き込みは毎回承認が必要です。',
  },
  'workspace-write': {
    label: 'ワークスペース',
    description: 'ワークスペース内の編集とコマンドは自動で実行し、範囲外は承認を求めます。',
  },
  'danger-full-access': {
    label: 'フルアクセス',
    description: '制限も承認もありません。信頼できる環境でのみ使ってください。',
  },
}

const EFFORT_LABELS: Record<string, string> = {
  '': '標準',
  off: 'オフ',
  none: 'なし',
  minimal: '最小',
  low: '低',
  medium: '中',
  high: '高',
  xhigh: '最高',
  max: '最大',
  persistent: '持続',
}

export function effortLabel(value: string, fallback?: string) {
  return EFFORT_LABELS[value] ?? fallback ?? value
}

/** Reasoning levels from lightest to deepest (Rpi names). */
const EFFORT_ORDER = ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max']
/** Persistent is an explicit mode, not a substitute for any fixed level. */
const PICKABLE_EFFORTS = ['low', 'medium', 'high', 'xhigh', 'max', 'persistent']
const DEFAULT_EFFORT = 'medium'

/** The model's levels the picker shows, lightest first. */
export function pickableEfforts<T extends { value: string }>(efforts: T[]): T[] {
  return efforts
    .filter((effort) => PICKABLE_EFFORTS.includes(effort.value))
    .sort((a, b) => PICKABLE_EFFORTS.indexOf(a.value) - PICKABLE_EFFORTS.indexOf(b.value))
}

/**
 * The offered level closest to the wanted one (mirrors the server): the level
 * itself, else the deepest offered below it, else the lightest above it.
 */
export function nearestEffort(wanted: string, offered: string[]): string {
  if (wanted === 'persistent' && offered.includes(wanted)) return wanted
  offered = offered.filter((level) => level !== 'persistent')
  if (!offered.length) return wanted
  const target = EFFORT_ORDER.includes(wanted) ? wanted : DEFAULT_EFFORT
  if (offered.includes(target)) return target
  const rank = EFFORT_ORDER.indexOf(target)
  const below = offered.filter((value) => EFFORT_ORDER.indexOf(value) < rank)
  const pool = below.length ? below : offered
  return [...pool].sort((a, b) => below.length
    ? EFFORT_ORDER.indexOf(b) - EFFORT_ORDER.indexOf(a)
    : EFFORT_ORDER.indexOf(a) - EFFORT_ORDER.indexOf(b))[0]
}

/** Use the same level for the picker and a model switch, including provider defaults. */
export function effortChoices(catalog: Catalog | undefined, model: string | null, value: string) {
  const command = ['command-code', 'command-code-claude'].includes(parseModel(model)?.provider ?? '')
  const available = (model && catalog?.effortsByModel[model]) || (command ? [] : catalog?.fallbackEfforts ?? [])
  const efforts = pickableEfforts(available)
  const hasDefault = command && available.some((entry) => entry.value === '')
  const choices = hasDefault ? [{ value: '', name: '既定' }, ...efforts] : efforts
  const current = !efforts.length || (hasDefault && !value) ? '' : nearestEffort(value, efforts.map((effort) => effort.value))
  return { choices, current, hasDefault }
}

/** How a workspace is named in the UI: My PC, the project's name, or the folder name. */
export function workspaceLabel(workspace: string, myPc: string | null | undefined, names?: Record<string, string> | null) {
  if (myPc && workspace === myPc) return 'My PC'
  return names?.[workspace] || basename(workspace)
}

export function parseModel(value: string | null | undefined): { provider: string; id: string } | null {
  if (!value) return null
  try {
    const [provider, id] = JSON.parse(value)
    if (typeof provider === 'string' && typeof id === 'string') return { provider, id }
  } catch {}
  return null
}

// ------------------------------------------------------------------ tools

export type ToolIcon = 'terminal' | 'edit' | 'create' | 'read' | 'search' | 'web' | 'desktop' | 'agent' | 'plan' | 'image' | 'tool'

interface ToolSummary {
  icon: ToolIcon
  verb: string
  target: string
  added?: number
  removed?: number
  detail?: { kind: 'diff'; lines: DiffLine[] } | { kind: 'code'; text: string } | null
  /** One diff per file the call changed, shown above the detail (a PTC js cell). */
  files?: { path: string; lines: DiffLine[] }[]
  /** Attachment files to show under the row (generated images). */
  images?: string[]
  /** Where the tool saved its file, relative to the workspace. */
  savedPath?: string
  /** How many helper calls a PTC js cell made, when more than one. */
  calls?: number
}

/** The engine's names for the fs calls it counts, as a cell writes them. */
const OP_NAMES: Record<string, string> = { fsRead: 'readFile', fsWrite: 'writeFile' }

/**
 * How often a PTC js cell called each helper (`ops` of ptc/engine/PROTOCOL.md, also summed by
 * `session.data`): the sum, and the names most used first. Null for a call saved without it.
 */
export function ptcOps(value: unknown): { total: number; text: string } | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  const counts = Object.entries(value)
    .filter((entry): entry is [string, number] => typeof entry[1] === 'number' && entry[1] > 0)
    .sort((a, b) => b[1] - a[1])
  return {
    total: counts.reduce((sum, [, n]) => sum + n, 0),
    text: counts.map(([name, n]) => `${OP_NAMES[name] ?? name} ${n}`).join(' · '),
  }
}

const PREVIEW_LINE = /^\[agent-desk-preview\] ([a-f0-9-]+\.(?:png|jpg|webp))$/gm

export interface DiffLine {
  type: 'add' | 'del' | 'ctx' | 'gap'
  text: string
}

const str = (value: unknown) => (typeof value === 'string' ? value : value == null ? '' : JSON.stringify(value))

function firstLine(text: string, max = 120) {
  const line = text.split(/\r?\n/).find((part) => part.trim()) ?? ''
  const more = text.trim().includes('\n') ? ' …' : ''
  return line.length > max ? `${line.slice(0, max - 1)}…` : line + more
}

/** Unified diff lines for one replacement, with nearby context collapsed. */
function diffFor(before: string, after: string, context = 3): { lines: DiffLine[]; added: number; removed: number } {
  const lines: DiffLine[] = []
  let added = 0
  let removed = 0
  for (const part of diffLines(before, after)) {
    const rows = part.value.replace(/\n$/, '').split('\n')
    if (part.added) {
      added += rows.length
      rows.forEach((text) => lines.push({ type: 'add', text }))
    } else if (part.removed) {
      removed += rows.length
      rows.forEach((text) => lines.push({ type: 'del', text }))
    } else {
      rows.forEach((text) => lines.push({ type: 'ctx', text }))
    }
  }
  // Collapse long unchanged runs.
  const keep = lines.map((line, index) => line.type !== 'ctx'
    || lines.slice(Math.max(0, index - context), index + context + 1).some((other) => other.type !== 'ctx'))
  const collapsed: DiffLine[] = []
  lines.forEach((line, index) => {
    if (keep[index]) collapsed.push(line)
    else if (collapsed.at(-1)?.type !== 'gap') collapsed.push({ type: 'gap', text: '' })
  })
  return { lines: collapsed, added, removed }
}

function filePath(input: Record<string, unknown>) {
  return str(input.file_path ?? input.path ?? input.filePath ?? input.target_file ?? '')
}

/**
 * Codex fileChange carries one unified diff per file in a single tool item; a PTC js cell's
 * `changes` has the same per-file diff with its counts, which stay exact when the diff was cut.
 */
function patchChanges(list: unknown) {
  if (!Array.isArray(list)) return null
  return list.flatMap((value: unknown) => {
    if (!value || typeof value !== 'object') return []
    const change = value as Record<string, unknown>
    if (typeof change.path !== 'string' || !change.path) return []
    const diff = typeof change.diff === 'string' ? change.diff : ''
    let added = 0, removed = 0
    if (typeof change.added === 'number' && typeof change.removed === 'number') {
      added = change.added
      removed = change.removed
    } else {
      for (const line of diff.split('\n')) {
        if (line.startsWith('+') && !line.startsWith('+++ ')) added++
        else if (line.startsWith('-') && !line.startsWith('--- ')) removed++
      }
    }
    const kind = change.kind && typeof change.kind === 'object' ? (change.kind as Record<string, unknown>).type : null
    return [{ path: change.path, diff, added, removed, created: kind === 'add' || change.created === true, truncated: change.truncated === true }]
  })
}

/** A unified diff as DiffView lines: the unchanged lines between hunks, and what was cut, show as a gap. */
function unifiedLines(diff: string, truncated: boolean): DiffLine[] {
  const lines: DiffLine[] = []
  const gap = () => { if (lines.at(-1)?.type !== 'gap') lines.push({ type: 'gap', text: '' }) }
  for (const row of diff.split('\n')) {
    // A first hunk that starts at the top of the file has nothing above it.
    if (row.startsWith('@@')) { if (lines.length || !/^@@ -[01](?:,|\s)/.test(row)) gap() }
    else if (row.startsWith('+')) lines.push({ type: 'add', text: row.slice(1) })
    else if (row.startsWith('-')) lines.push({ type: 'del', text: row.slice(1) })
    else if (row.startsWith(' ')) lines.push({ type: 'ctx', text: row.slice(1) })
  }
  if (truncated) gap()
  return lines
}

const BROWSER_VERBS: Record<string, string> = {
  new_page: 'ブラウザで開く',
  navigate_page: 'ページを移動',
  select_page: 'タブを切り替え',
  close_page: 'タブを閉じる',
  list_pages: 'タブ一覧',
  take_snapshot: 'ページを読み取り',
  take_screenshot: 'スクリーンショット',
  click: 'クリック',
  hover: 'ホバー',
  drag: 'ドラッグ',
  fill: '入力',
  fill_form: 'フォームに入力',
  type_text: '文字を入力',
  press_key: 'キー入力',
  upload_file: 'ファイルを添付',
  handle_dialog: 'ダイアログに応答',
  wait_for: '表示を待つ',
  evaluate_script: 'スクリプトを実行',
  list_console_messages: 'コンソールを確認',
  get_console_message: 'コンソールを確認',
  list_network_requests: '通信を確認',
  get_network_request: '通信を確認',
  emulate: 'エミュレート',
  resize_page: 'サイズを変更',
  new_tab: 'ブラウザで開く',
  navigate: 'ページを移動',
  switch_tab: 'タブを切り替え',
  close_tab: 'タブを閉じる',
  list_tabs: 'タブ一覧',
  read_page: 'ページを読み取り',
  browser_screenshot: 'スクリーンショット',
  press: 'キー入力',
  scroll: 'スクロール',
  back: '前のページへ戻る',
}

const DESKTOP_VERBS: Record<string, string> = {
  screenshot: '画面を確認',
  zoom: '画面を拡大',
  click: 'クリック',
  move_mouse: 'マウスを移動',
  drag: 'ドラッグ',
  scroll: 'スクロール',
  type_text: '文字を入力',
  press_keys: 'キー入力',
  list_windows: 'ウィンドウ一覧',
  focus_window: 'ウィンドウを切り替え',
  wait: '待機',
  ui_list: 'アプリ・ウィンドウ一覧',
  ui_snapshot: '画面の要素を取得',
  ui_find: '要素を検索',
  ui_act: '要素を操作',
}

const summaries = new WeakMap<ToolItem, { workspace: string | null | undefined; summary: ToolSummary }>()

/**
 * The one-line summary of a tool call. A turn's items are not changed once
 * received, and the store hands back the same object for an item that did not
 * change, so the summary (and its diff) is computed once per item.
 */
export function summarizeTool(item: ToolItem, workspace?: string | null): ToolSummary {
  const cached = summaries.get(item)
  if (cached && cached.workspace === workspace) return cached.summary
  const summary = computeSummary(item, workspace)
  summaries.set(item, { workspace, summary })
  return summary
}

/**
 * What an approval card shows: the whole call as the model made it, its output left out. Not the
 * row's detail cut at the first blank line, which would hide the rest of a command with one.
 */
export function approvalText(item: ToolItem, workspace?: string | null): string {
  const summary = computeSummary({ ...item, output: undefined }, workspace)
  return summary.detail?.kind === 'code' ? summary.detail.text : `${summary.verb} ${summary.target}`
}

/**
 * The fixed-model delegation tools Agent Planet gives Rpi tasks (FIXED_TOOLS in crates/ad-server/src/tasks/subagents), by the model family they run.
 * `subagent_openscale` is no longer offered (OpenScale was removed); its label stays so older transcripts still name the tool.
 */
const PINNED_SUBAGENTS: Record<string, string> = {
  subagent_claude: 'Claude', subagent_gpt: 'GPT', subagent_deepseek: 'DeepSeek', subagent_opencode_go: 'OpenCode Go',
  subagent_command_code: 'Command Code', subagent_command_code_claude: 'Command Code', subagent_openscale: 'OpenScale', subagent_local: 'ローカル',
}

const isArgs = (input: unknown): input is Record<string, unknown> => !!input && typeof input === 'object' && !Array.isArray(input)

/** A tool call's arguments; none when the model's were not an object (`ToolItem.input`). */
export function toolArgs(item: ToolItem): Record<string, unknown> {
  return isArgs(item.input) ? item.input : {}
}

function computeSummary(item: ToolItem, workspace?: string | null): ToolSummary {
  const name = item.name.toLowerCase()
  const output = item.output ?? ''
  // Arguments that are not an object (a call cut off mid-way): what the model sent is all there is to show.
  if (item.input != null && !isArgs(item.input)) {
    const text = str(item.input)
    return { icon: 'tool', verb: item.name, target: firstLine(text), detail: { kind: 'code', text: [text, output].filter(Boolean).join('\n\n') } }
  }
  const input = toolArgs(item)

  // Agent Planet Browser retains the chrome tool names in saved conversations.
  if (name.startsWith('mcp__chrome__')) {
    const action = name.slice('mcp__chrome__'.length)
    if (action === 'advanced' && typeof input.name === 'string') {
      return {
        icon: 'web',
        verb: input.arguments == null ? 'ブラウザ機能を確認' : 'ブラウザで実行',
        target: firstLine(input.name),
        detail: output ? { kind: 'code', text: output } : null,
      }
    }
    const verb = BROWSER_VERBS[action] ?? `ブラウザ: ${action}`
    const target = str(input.url ?? input.value ?? input.key ?? input.text ?? input.uid ?? '')
    const script = str(input.function ?? '')
    const text = [script, output].filter(Boolean).join('\n\n')
    return { icon: 'web', verb, target: firstLine(target), detail: text ? { kind: 'code', text } : null }
  }

  // The desktop tool (desktop-mcp.js, mounted as the "desktop" MCP server).
  if (name.startsWith('mcp__desktop__')) {
    const action = name.slice('mcp__desktop__'.length)
    const verb = DESKTOP_VERBS[action] ?? `デスクトップ: ${action}`
    const x = input.x ?? input.start_x
    const y = input.y ?? input.start_y
    const at = x !== undefined && y !== undefined ? `(${str(x)}, ${str(y)})` : ''
    // The ui_* tools name an element by ref or app; ui_act also shows its action ("click @s1:e3"), not the text it types.
    const element = [input.action, input.ref ?? input.app ?? input.name ?? input.role].map((part) => str(part ?? '')).filter(Boolean).join(' ')
    const target = action.startsWith('ui_') ? element : str(input.text ?? input.keys ?? input.title ?? input.direction ?? '') || at
    return { icon: 'desktop', verb, target: firstLine(target), detail: output ? { kind: 'code', text: output } : null }
  }

  // The image tool (imagegen-mcp.js, mounted as the "imagegen" MCP server).
  if (name === 'mcp__imagegen__generate_image') {
    const images = [...output.matchAll(PREVIEW_LINE)].map((match) => match[1])
    const text = output.replace(PREVIEW_LINE, '').trim()
    const savedPath = /^Saved the image to (.+?) \(/m.exec(output)?.[1]
    return { icon: 'image', verb: '画像を生成', target: firstLine(str(input.prompt ?? '')), detail: text ? { kind: 'code', text } : null, images, savedPath }
  }

  // PTC's js tool (crates/ad-ptc): the code, the data passed beside it, how often it called each
  // helper, then what it printed. Its commands are items of their own (name "sh", parentCallId),
  // shown by the branch below.
  if (name === 'js') {
    const code = str(input.code)
    const data = input.data === undefined || input.data === null ? '' : JSON.stringify(input.data, null, 2)
    const shownData = data.length > 20_000 ? `${data.slice(0, 20_000)}\n…` : data
    const ops = ptcOps(item.ops)
    const parts = [code, shownData && `// data\n${shownData}`, ops && ops.text && `// ${ops.text}`, output && `// 出力\n${output}`].filter(Boolean)
    const detail = { kind: 'code' as const, text: parts.join('\n\n') }
    const calls = ops && ops.total > 1 ? { calls: ops.total } : {}
    // The files it changed through write/edit/editLines, as the edit tools show theirs; also when it threw afterwards.
    const changes = patchChanges(item.changes)
    if (!changes?.length) return { icon: 'terminal', verb: 'JavaScript', target: firstLine(code), detail, ...calls }
    return {
      icon: 'terminal',
      verb: 'JavaScript',
      target: firstLine(code),
      ...calls,
      added: changes.reduce((sum, change) => sum + change.added, 0),
      removed: changes.reduce((sum, change) => sum + change.removed, 0),
      files: changes.map((change) => ({ path: relativePath(change.path, workspace), lines: unifiedLines(change.diff, change.truncated) })),
      detail,
    }
  }
  if (['bash', 'pwsh', 'shell', 'powershell', 'terminal_send', 'terminal_open', 'run_code'].includes(name) || 'command' in input) {
    const command = str(input.command ?? input.code ?? input.input ?? input.text)
    return {
      icon: 'terminal',
      verb: name === 'run_code' ? 'コードを実行' : '実行',
      target: firstLine(command || item.name),
      detail: { kind: 'code', text: `${name === 'run_code' ? '' : '$ '}${command}${output ? `\n\n${output}` : ''}` },
    }
  }
  if (name === 'edit' || name === 'str_replace_editor' || name === 'multi_edit') {
    const changes = patchChanges(input.changes)
    if (changes) {
      const target = changes.length === 1 ? relativePath(changes[0].path, workspace) : `${changes.length} ファイル`
      const text = output || changes.map((change) => `${change.path}\n${change.diff}`).join('\n\n')
      return { icon: 'edit', verb: '編集', target,
        ...(item.status === 'completed' ? { added: changes.reduce((sum, change) => sum + change.added, 0), removed: changes.reduce((sum, change) => sum + change.removed, 0) } : {}),
        detail: text ? { kind: 'code', text } : null }
    }
    const path = relativePath(filePath(input), workspace)
    if (item.status === 'failed') return { icon: 'edit', verb: '編集', target: path, detail: output ? { kind: 'code', text: output } : null }
    const before = str(input.old_string ?? input.old_str)
    const after = str(input.new_string ?? input.new_str ?? input.file_text)
    if (before || after) {
      const diff = diffFor(before, after)
      return { icon: 'edit', verb: '編集', target: path, added: diff.added, removed: diff.removed, detail: { kind: 'diff', lines: diff.lines } }
    }
    return { icon: 'edit', verb: '編集', target: path, detail: output ? { kind: 'code', text: output } : null }
  }
  if (name === 'write') {
    const path = relativePath(filePath(input), workspace)
    if (item.status === 'failed') return { icon: 'create', verb: '書き込み', target: path, detail: output ? { kind: 'code', text: output } : null }
    const content = str(input.content)
    const lines = content ? content.replace(/\n$/, '').split('\n') : []
    return {
      icon: 'create',
      verb: '書き込み',
      target: path,
      added: lines.length,
      removed: 0,
      detail: { kind: 'diff', lines: lines.slice(0, 400).map((text) => ({ type: 'add' as const, text })) },
    }
  }
  if (name === 'read' || name === 'read_image' || name === 'view') {
    return { icon: name === 'read_image' ? 'image' : 'read', verb: '読み込み', target: relativePath(filePath(input), workspace), detail: output ? { kind: 'code', text: output } : null }
  }
  // The app's web_search ({queries}) and Codex's webSearch item ({query, action}). The output
  // is what the model read: the digest and its "Sources:" list.
  if (name === 'web_search') {
    const queries = Array.isArray(input.queries) ? input.queries.map(str).join(', ') : ''
    const action = (input.action ?? {}) as Record<string, unknown>
    const target = queries || str(input.query || action.query || '')
    return { icon: 'web', verb: 'Web 検索', target: firstLine(target), detail: output ? { kind: 'code', text: output } : null }
  }
  if (name === 'glob' || name === 'grep' || name.includes('search') && !name.includes('web')) {
    const pattern = str(input.pattern ?? input.query ?? input.glob)
    return { icon: 'search', verb: '検索', target: pattern, detail: output ? { kind: 'code', text: output } : null }
  }
  if (name.includes('web') || name.includes('fetch') || name.includes('browse')) {
    return { icon: 'web', verb: 'Web', target: str(input.url ?? input.query ?? ''), detail: output ? { kind: 'code', text: output } : null }
  }
  if (/team/.test(name)) {
    return { icon: 'agent', verb: 'チーム', target: firstLine(str(input.description ?? input.prompt ?? input.name ?? '')), detail: output ? { kind: 'code', text: output } : null }
  }
  if (name.includes('agent') || name.includes('subagent') || name === 'task') {
    const family = PINNED_SUBAGENTS[name]
    const verb = family ? `サブエージェント（${family}）` : 'サブエージェント'
    return { icon: 'agent', verb, target: firstLine(str(input.description ?? input.prompt ?? '')), detail: output ? { kind: 'code', text: output } : null }
  }
  if (name.includes('plan') || name.includes('todo') || name.includes('goal')) {
    return { icon: 'plan', verb: '計画', target: firstLine(str(input.title ?? input.objective ?? '')), detail: output ? { kind: 'code', text: output } : null }
  }
  const args = Object.keys(input).length ? JSON.stringify(input, null, 2) : ''
  return {
    icon: 'tool',
    verb: item.name,
    target: '',
    detail: args || output ? { kind: 'code', text: [args, output].filter(Boolean).join('\n\n') } : null,
  }
}

interface FileChange {
  path: string
  added: number
  removed: number
  created: boolean
}

/** Files a turn changed, aggregated across write and edit tool calls and PTC js cells. */
export function fileChanges(turn: Turn, workspace?: string | null): FileChange[] {
  const byPath = new Map<string, FileChange>()
  for (const item of turn.items) {
    if (item.type !== 'tool') continue
    const name = item.name.toLowerCase()
    const changes = name === 'js' ? patchChanges(item.changes) : name === 'edit' ? patchChanges(toolArgs(item).changes) : null
    // A js cell that threw after a write still changed the file.
    if (item.status !== 'completed' && !(name === 'js' && changes?.length)) continue
    if (changes) {
      for (const change of changes) {
        const path = relativePath(change.path, workspace)
        const entry = byPath.get(path) ?? { path, added: 0, removed: 0, created: false }
        entry.added += change.added
        entry.removed += change.removed
        entry.created ||= change.created
        byPath.set(path, entry)
      }
      continue
    }
    const summary = summarizeTool(item, workspace)
    if (summary.icon !== 'edit' && summary.icon !== 'create') continue
    if (!summary.target) continue
    const entry = byPath.get(summary.target) ?? { path: summary.target, added: 0, removed: 0, created: false }
    entry.added += summary.added ?? 0
    entry.removed += summary.removed ?? 0
    if (summary.icon === 'create') entry.created = true
    byPath.set(summary.target, entry)
  }
  return [...byPath.values()]
}

/**
 * Copies text. The Clipboard API needs a secure context, which a phone's
 * plain-HTTP tailnet address is not, so that case selects a hidden field.
 */
export async function copyText(text: string) {
  if (window.isSecureContext && navigator.clipboard) return navigator.clipboard.writeText(text)
  const area = document.createElement('textarea')
  area.value = text
  area.setAttribute('readonly', '')
  area.style.position = 'fixed'
  area.style.opacity = '0'
  document.body.appendChild(area)
  try {
    area.focus()
    area.select()
    area.setSelectionRange(0, text.length)
    if (!document.execCommand('copy')) throw new Error('copy failed')
  } finally {
    area.remove()
  }
}
