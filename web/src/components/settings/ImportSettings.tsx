import { useEffect, useRef, useState } from 'react'
import { AlertTriangle, Copy, FolderOpen, Loader2 } from 'lucide-react'
import { request, toast } from '../../store'
import { requestErrorMessage } from '../../rpc-client'
import { copyText } from '../../util'
import { dateTime } from './shared'
import './ImportSettings.css'

// The shapes of the import.* replies (crates/ad-import/src/report.rs).
interface Excluded {
  label: string
  reason: string
  count: number
  titles: string[]
}

interface Preview {
  source: string
  oldApp: 'running' | 'stopped' | 'unknown'
  tasks: { toImport: number; alreadyPresent: number; deleted: number }
  settings: 'ready' | 'earlier' | 'missing' | 'unreadable'
  myPc: { files: number; bytes: number }
  skills: string[]
  instructions: boolean
  credentials: boolean
  excluded: Excluded[]
  problems: string[]
}

interface Names {
  count: number
  names: string[]
}

interface CopyReport {
  label: string
  copied: number
  same: number
  notRestored: number
  conflicts: Names
  skipped: Names
  failed: Names
}

interface Problem {
  title: string
  reason: string
}

interface Report {
  source: string
  finishedAt: number
  cancelled: boolean
  tasks: { imported: number; alreadyPresent: number; deleted: number; failed: Problem[]; warnings: Problem[] }
  settings: { status: 'imported' | 'earlier' | 'missing' | 'failed'; message: string | null; kept: string[]; notes: string[] }
  files: CopyReport[]
  excluded: Excluded[]
  credentials: { requested: boolean; lines: string[] }
  claudeInstructions: string | null
  notes: string[]
}

interface Progress {
  phase: 'files' | 'settings' | 'tasks' | 'credentials'
  done: number
  total: number
}

interface Status {
  running: boolean
  progress: Progress | null
  report: Report | null
  error: string | null
}

const POLL_MS = 700

const SETTINGS_STATE: Record<Preview['settings'], string> = {
  ready: '取り込みます（このアプリで変えた値は残します）',
  earlier: '以前の取り込みで反映済みです',
  missing: '旧版の設定はありません',
  unreadable: '旧版の設定を読めません',
}

function size(bytes: number) {
  if (bytes < 1024 * 1024) return `${Math.ceil(bytes / 1024)} KB`
  return `${(bytes / 1024 / 1024).toFixed(bytes < 100 * 1024 * 1024 ? 1 : 0)} MB`
}

function progressText(progress: Progress | null) {
  if (!progress) return '準備しています…'
  if (progress.phase === 'tasks') return `タスクを取り込んでいます（${progress.done}/${progress.total}）`
  return { files: 'ファイルを写しています…', settings: '設定を反映しています…', credentials: '仕上げています…' }[progress.phase]
}

function Lines({ lines }: { lines: string[] }) {
  if (!lines.length) return null
  return (
    <ul className="import-list">
      {lines.map((line, index) => <li key={index}>{line}</li>)}
    </ul>
  )
}

function ExcludedList({ groups }: { groups: Excluded[] }) {
  if (!groups.length) return null
  return (
    <div className="import-block">
      <h4>取り込まないもの</h4>
      {groups.map((group) => (
        <details key={group.label} className="import-excluded">
          <summary>{group.label}（{group.count} 件）</summary>
          <p className="muted">{group.reason}</p>
          <Lines lines={group.titles} />
          {group.titles.length > 0 && group.count > group.titles.length && <p className="muted">ほか {group.count - group.titles.length} 件</p>}
        </details>
      ))}
    </div>
  )
}

function Listed({ label, names }: { label: string; names: Names }) {
  if (!names.count) return null
  return (
    <details>
      <summary>{label} {names.count} 件</summary>
      <Lines lines={names.names} />
      {names.count > names.names.length && <p className="muted">ほか {names.count - names.names.length} 件</p>}
    </details>
  )
}

function Files({ parts }: { parts: CopyReport[] }) {
  return parts.map((part) => (
    <div key={part.label} className="import-block">
      <h4>{part.label}</h4>
      <p>
        {part.copied} 件を写しました
        {part.same > 0 && `、${part.same} 件は同じものがありました`}
        {part.notRestored > 0 && `、以前の取り込みのあとで削除した ${part.notRestored} 件は戻していません`}
      </p>
      <Listed label="同じ名前の別のファイルがあるため、このアプリのものを残しました:" names={part.conflicts} />
      <Listed label="写さなかったもの:" names={part.skipped} />
      <Listed label="写せなかったもの:" names={part.failed} />
    </div>
  ))
}

function ReportView({ report }: { report: Report }) {
  const { tasks, settings } = report
  const settingsText = {
    imported: '設定を反映しました',
    earlier: '設定は以前の取り込みで反映済みです',
    missing: '旧版の設定はありませんでした',
    failed: '設定は取り込めませんでした',
  }[settings.status]
  return (
    <section className="account-card" aria-label="取り込みの結果">
      <div className="account-head">
        <div>
          <h3>{report.cancelled ? '取り込みを途中で止めました' : '取り込みの結果'}</h3>
          <p className="muted"><code>{report.source}</code>・{dateTime(report.finishedAt)}</p>
        </div>
      </div>
      {report.cancelled && <p className="notice notice-warning">アプリの終了で止まりました。もう一度実行すると続きから取り込みます。</p>}
      <div className="import-block">
        <h4>タスク</h4>
        <p>
          {tasks.imported} 件を取り込みました
          {tasks.alreadyPresent > 0 && `（取り込み済み ${tasks.alreadyPresent} 件）`}
          {tasks.deleted > 0 && `。削除した ${tasks.deleted} 件は戻していません`}
        </p>
        {tasks.failed.length > 0 && (
          <>
            <p className="form-error">取り込めなかったタスク {tasks.failed.length} 件</p>
            <Lines lines={tasks.failed.map((problem) => `${problem.title}: ${problem.reason}`)} />
          </>
        )}
        {tasks.warnings.length > 0 && (
          <details>
            <summary>注意 {tasks.warnings.length} 件</summary>
            <Lines lines={tasks.warnings.map((problem) => `${problem.title}: ${problem.reason}`)} />
          </details>
        )}
      </div>
      <div className="import-block">
        <h4>設定</h4>
        <p className={settings.status === 'failed' ? 'form-error' : undefined}>{settingsText}{settings.message && `: ${settings.message}`}</p>
        {settings.kept.length > 0 && <p>このアプリで変えていたため、そのままにした項目: {settings.kept.join('、')}</p>}
        <Lines lines={settings.notes} />
      </div>
      <Files parts={report.files} />
      <div className="import-block">
        <h4>API キーとログイン</h4>
        <Lines lines={report.credentials.lines} />
      </div>
      {report.claudeInstructions && (
        <div className="import-block">
          <h4>旧版が Claude Code に渡していた指示</h4>
          <p className="muted">旧版の設定にパーソナライズがなかったので表示します。自動では取り込みません。必要なら「パーソナライズ」に貼り付けてください。</p>
          <pre className="import-text">{report.claudeInstructions}</pre>
          <button type="button" className="button" onClick={() => void copyText(report.claudeInstructions ?? '').then(() => toast('コピーしました'), () => toast('コピーできませんでした', 'error'))}>
            <Copy size={14} /> コピー
          </button>
        </div>
      )}
      <Lines lines={report.notes} />
      <ExcludedList groups={report.excluded} />
    </section>
  )
}

export function ImportSettings() {
  const [source, setSource] = useState('')
  const [preview, setPreview] = useState<Preview | null>(null)
  const [status, setStatus] = useState<Status | null>(null)
  const [apiKeys, setApiKeys] = useState(false)
  const [busy, setBusy] = useState<'pick' | 'preview' | 'run' | null>(null)
  const [error, setError] = useState<string | null>(null)
  const alive = useRef(true)

  const readStatus = async () => {
    try {
      const next = await request<Status>('import.status')
      if (alive.current) setStatus(next)
      return next
    } catch {
      return null
    }
  }

  useEffect(() => {
    alive.current = true
    void (async () => {
      const current = await readStatus()
      let found = current?.report?.source ?? null
      if (!found) found = (await request<{ path: string | null }>('import.defaultSource').catch(() => null))?.path ?? null
      if (found && alive.current) setSource((typed) => typed || found)
    })()
    return () => { alive.current = false }
  }, [])

  const running = busy === 'run' || Boolean(status?.running)
  // Also follows an import started before this screen was opened.
  useEffect(() => {
    if (!running) return
    const timer = setInterval(() => void readStatus(), POLL_MS)
    return () => clearInterval(timer)
  }, [running])

  const change = (path: string) => {
    setSource(path)
    setPreview(null)
    setError(null)
  }

  const check = async (path = source) => {
    setBusy('preview')
    setError(null)
    setPreview(null)
    try {
      const result = await request<{ preview: Preview }>('import.preview', { source: path })
      setPreview(result.preview)
    } catch (failure) {
      setError(requestErrorMessage(failure))
    } finally {
      setBusy(null)
    }
  }

  const pick = async () => {
    setBusy('pick')
    setError(null)
    try {
      const { path } = await request<{ path: string | null }>('import.pickSource')
      if (path) {
        change(path)
        await check(path)
      }
    } catch (failure) {
      setError(requestErrorMessage(failure))
    } finally {
      setBusy(null)
    }
  }

  const run = async () => {
    if (!preview) return
    setBusy('run')
    setError(null)
    setStatus({ running: true, progress: null, report: null, error: null })
    try {
      const { report } = await request<{ report: Report }>('import.run', { source: preview.source, apiKeys })
      setStatus({ running: false, progress: null, report, error: null })
      setPreview(null)
      setApiKeys(false)
    } catch (failure) {
      setError(requestErrorMessage(failure))
      await readStatus()
    } finally {
      setBusy(null)
    }
  }

  return (
    <div className="settings-section">
      <section className="account-card">
        <div className="account-head">
          <div>
            <h3>旧版の Agent Desk から取り込む</h3>
            <p className="muted">通常タスク、My PC、設定、スキルを写します。旧版のデータは読むだけで変えません。何度実行しても重複しません。旧版を終了してから実行してください。</p>
          </div>
        </div>
        <div className="inline-form wrap">
          <input
            type="text"
            className="import-path"
            value={source}
            onChange={(event) => change(event.target.value)}
            placeholder="旧版のデータフォルダー"
            aria-label="旧版のデータフォルダー"
            disabled={running}
          />
          <button type="button" className="button" disabled={busy !== null || running} onClick={() => void pick()}>
            <FolderOpen size={14} /> フォルダーを選択…
          </button>
          <button type="button" className="button" disabled={busy !== null || running || !source.trim()} onClick={() => void check()}>
            {busy === 'preview' && <Loader2 size={14} className="spin" />} 確認する
          </button>
        </div>
        {error && <p className="form-error" role="alert">{error}</p>}
        {!error && !running && status?.error && <p className="form-error">前回の取り込み: {status.error}</p>}
        {running && (
          <p className="login-status" role="status"><Loader2 size={14} className="spin" /> {progressText(status?.progress ?? null)}</p>
        )}
      </section>
      {preview && !running && (
        <section className="account-card" aria-label="取り込む内容">
          <h3 className="import-title">取り込む内容</h3>
          {preview.oldApp === 'running' && (
            <p className="notice notice-warning"><AlertTriangle size={14} /> 旧版の Agent Desk が起動中です。終了してから「確認する」を押してください。</p>
          )}
          {preview.oldApp === 'unknown' && (
            <p className="notice notice-warning"><AlertTriangle size={14} /> 旧版が起動中かを確認できません。起動中なら終了してください。</p>
          )}
          {preview.problems.map((problem) => <p key={problem} className="notice notice-warning">{problem}</p>)}
          <dl className="about">
            <dt>通常タスク</dt>
            <dd>
              {preview.tasks.toImport} 件
              {preview.tasks.alreadyPresent > 0 && `（取り込み済み ${preview.tasks.alreadyPresent} 件）`}
              {preview.tasks.deleted > 0 && `（削除した ${preview.tasks.deleted} 件は戻しません）`}
            </dd>
            <dt>設定</dt><dd>{SETTINGS_STATE[preview.settings]}</dd>
            <dt>My PC</dt><dd>{preview.myPc.files} ファイル（{size(preview.myPc.bytes)}）</dd>
            <dt>スキル</dt><dd>{preview.skills.length ? preview.skills.join('、') : 'なし'}</dd>
            <dt>全体向けの指示</dt><dd>{preview.instructions ? 'あり（AGENTS.md）' : 'なし'}</dd>
          </dl>
          <ExcludedList groups={preview.excluded} />
          <label className="import-check">
            <input type="checkbox" checked={apiKeys} onChange={(event) => setApiKeys(event.target.checked)} />
            <span>
              API キーも写す
              <span className="muted">このアプリに未設定のものだけです。ChatGPT・Codex・Claude Code のログインは写しません。</span>
            </span>
          </label>
          <div className="account-actions">
            <button type="button" className="button primary" disabled={busy !== null || preview.oldApp === 'running'} onClick={() => void run()}>
              取り込む
            </button>
          </div>
        </section>
      )}
      {status?.report && !running && <ReportView report={status.report} />}
    </div>
  )
}
