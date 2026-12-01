import { type ReactNode, useState } from 'react'
import { AlertTriangle, Check, Download, Loader2, RefreshCw } from 'lucide-react'
import { act, openExternal, useStore } from '../../store'
import type { Updates } from '../../types'
import { dateTime } from './shared'
import { commandCodeStatus } from '../../command-code-status'

/** How long a newly added model shows in the updates card. */
const RECENT_MODELS_MS = 7 * 24 * 60 * 60 * 1000

function Versions({ installed, available, url, children }: { installed: string | null; available: string | null; url?: string | null; children?: ReactNode }) {
  return (
    <span className="update-versions">
      <code>{installed ?? '—'}</code>
      {available && (url
        ? <button type="button" className="link-button" onClick={() => openExternal(url)} title="リリースノート"><code>→ {available}</code></button>
        : <code>→ {available}</code>)}
      {children}
    </span>
  )
}

function Latest() {
  return <Check size={15} className="update-ok" aria-label="最新" />
}

function UpdateButton({ busy, onClick }: { busy: boolean; onClick: () => void }) {
  return (
    <button type="button" className="button" disabled={busy} onClick={onClick}>
      {busy ? <Loader2 size={14} className="spin" /> : <Download size={14} />} 更新
    </button>
  )
}

/** Installed app and CLI versions, updates, and model list sync. */
function UpdatesCard({ updates }: { updates: Updates }) {
  const models = useStore((state) => state.server?.modelUpdate)
  const agyStatus = useStore((state) => state.server?.agyStatus)
  const agyVersion = useStore((state) => state.server?.agyVersion)
  const autoSync = useStore((state) => state.server?.settings.modelAutoUpdate) !== false
  const signedIn = useStore((state) => state.server?.accounts.chatgpt.signedIn)
  const opencodeConfigured = useStore((state) => state.server?.accounts.opencodeGo?.configured)
  const commandConfigured = useStore((state) => state.server?.accounts.commandCode?.configured)
  const [checking, setChecking] = useState(false)
  const busy = checking || updates.checking || models?.phase === 'checking' || models?.commandCode?.checking
  const recent = models?.lastAdded && Date.now() - models.lastAdded.at < RECENT_MODELS_MS ? models.lastAdded : null
  const recentModels = recent?.models.filter((model) => model.provider !== 'opencode-go') ?? []
  const recentOpenCode = recent?.models.filter((model) => model.provider === 'opencode-go') ?? []
  const command = models?.commandCode
  const commandStatus = commandCodeStatus(Boolean(commandConfigured), autoSync, command && { ...command, checking: command.checking || checking })
  const opencode = models?.opencodeGo
  const opencodeMissing = opencode?.missing?.length ?? 0
  const { codex, claude, agy, app } = updates
  // The update check reads it again each time; agy may have updated itself since the model list was read.
  const agyInstalled = agy.installed ?? agyVersion

  const check = async () => {
    setChecking(true)
    try {
      await Promise.all([act('updates.check'), act('modelUpdate.check')])
    } finally {
      setChecking(false)
    }
  }

  return (
    <section className="account-card">
      <div className="account-head">
        <h3>更新</h3>
        <button type="button" className="icon-button small" disabled={busy} onClick={() => void check()} aria-label="今すぐ確認">
          {busy ? <Loader2 size={14} className="spin" /> : <RefreshCw size={14} />}
        </button>
      </div>
      <div className="update-list">
        {app && (
          <div className="update-row">
            <span className="update-name">Agent Planet</span>
            <Versions installed={app.installed} available={app.available} url={app.url} />
            <span className="update-action">
              {app.available && app.method
                ? <UpdateButton busy={app.phase !== 'idle'} onClick={() => void act('updates.installApp')} />
                : !app.available && updates.checkedAt && !app.error && <Latest />}
            </span>
            {app.error && <p className="form-error">{app.error}</p>}
          </div>
        )}
        {/* No button: the app is built against one version of Codex, so a newer one is only announced. */}
        <div className="update-row">
          <span className="update-name">Codex（同梱）</span>
          <Versions installed={codex.installed} available={codex.available} />
          <span className="update-action">{!codex.available && updates.checkedAt && !codex.error && <Latest />}</span>
          {codex.error && <p className="form-error">{codex.error}</p>}
        </div>
        {(claude.installed || claude.error) && (
          <div className="update-row">
            <span className="update-name">Claude Code</span>
            <Versions installed={claude.installed} available={claude.available} />
            <span className="update-action">
              {claude.available
                ? <UpdateButton busy={claude.updating} onClick={() => void act('updates.updateClaude')} />
                : !claude.error && <Latest />}
            </span>
            {claude.error && <p className="form-error">{claude.error}</p>}
          </div>
        )}
        <div className="update-row">
          <span className="update-name">Antigravity（agy）</span>
          {agyInstalled
            ? <Versions installed={agyInstalled} available={agy.available} />
            : <span className="update-versions">{agyStatus === 'loading' ? '確認中…' : agyStatus === 'missing' ? '未検出' : 'バージョン不明'}</span>}
          <span className="update-action">
            {agy.available
              ? <UpdateButton busy={agy.updating} onClick={() => void act('updates.updateAgy')} />
              : agy.installed
                ? !agy.error && <Latest />
                : agyStatus === 'missing' && (
                  <button type="button" className="link-button" onClick={() => openExternal('https://antigravity.google/download')}>インストール手順</button>
                )}
          </span>
          {agy.error && <p className="form-error">{agy.error}</p>}
          {agyStatus === 'failed' && <p className="form-error">モデル一覧を取得できませんでした。</p>}
        </div>
        <div className="update-row">
          <span className="update-name">OpenCode Go</span>
          <span className="update-versions">
            {!opencodeConfigured ? 'API キー未設定'
              : !autoSync ? '自動同期オフ'
                : busy ? '確認中…'
                  : opencodeMissing ? `定義待ち ${opencodeMissing}件`
                    : opencode?.definitionError ? 'モデル定義の更新確認に失敗'
                      : recentOpenCode.length ? recentOpenCode.map((model) => model.name).join('、')
                        : opencode?.checkedAt ? '' : '未確認'}
          </span>
          <span className="update-action">
            {opencodeConfigured && autoSync && !busy && (opencodeMissing > 0 || opencode?.definitionError) && (
              <AlertTriangle size={15} className="update-warning" aria-label="モデル定義の同期が未完了" />
            )}
            {opencodeConfigured && autoSync && !busy && !models?.error && !opencode?.error && !opencodeMissing && !opencode?.definitionError && opencode?.checkedAt && <Latest />}
          </span>
          {opencodeConfigured && autoSync && opencode?.error && (
            <p className="form-error">OpenCode Go のモデル一覧を読み込めませんでした（前回の結果を使っています）</p>
          )}
        </div>
        <div className="update-row">
          <span className="update-name">Command Code</span>
          <span className="update-versions">{commandStatus.label}</span>
          <span className="update-action">
            {commandStatus.kind === 'checking' && <Loader2 size={15} className="spin" aria-label="確認中" />}
            {['error', 'apply-error', 'partial'].includes(commandStatus.kind) && <AlertTriangle size={15} className="update-warning" aria-label="同期が未完了" />}
            {commandStatus.kind === 'ready' && <Check size={15} className="update-ok" aria-label="一覧を同期済み" />}
          </span>
          {commandStatus.kind === 'error' && <p className="form-error">一覧を取得できませんでした。取得済みの一覧があれば使います。</p>}
          {commandStatus.kind === 'apply-error' && <p className="form-error">一覧を実行環境に反映できませんでした。「今すぐ確認」で再試行してください。</p>}
        </div>
        {models && (
          <div className="update-row">
            <span className="update-name">モデル</span>
            <span className="update-versions">
              {models.phase === 'checking' ? '確認中…' : recentModels.length ? recentModels.map((model) => model.name).join('、') : models.checkedAt ? '' : '未確認'}
            </span>
            <span className="update-action">{!busy && !models.error && models.account?.status !== 'error' && models.checkedAt && <Latest />}</span>
            {models.error && <p className="form-error">{models.error}</p>}
            {autoSync && signedIn && models.account?.status === 'error' && (
              <p className="form-error">ChatGPT のモデル一覧を読み込めませんでした（前回の結果を使っています）</p>
            )}
          </div>
        )}
      </div>
      {models && (
        <>
          <div className="setting compact">
            <div>
              <h3>モデル一覧を自動で同期する</h3>
            </div>
            <label className="switch">
              <input
                type="checkbox"
                checked={autoSync}
                onChange={(event) => void act('settings.update', { patch: { modelAutoUpdate: event.target.checked } })}
                aria-label="モデル一覧を自動で同期する"
              />
              <span />
            </label>
          </div>
          <details className="model-sync-details">
            <summary>同期の詳細</summary>
            <p className="muted">GPT はアカウントの一覧に、OpenCode Go と Command Code は各サービスの一覧に合わせます。そのほかのモデル定義はアプリに同梱のものです。</p>
            {commandConfigured && <p className="muted">Command Code の一覧: {command?.checkedAt ? `取得済み（${dateTime(command.checkedAt)}）` : '未取得'}。キーとプランの有効性は確認しません。</p>}
            {autoSync && (
              <p className="muted">
                ChatGPT アカウントの一覧:{' '}
                {!signedIn || models.account?.status === 'signed-out'
                  ? 'ChatGPT にサインインすると照合できます'
                  : models.account?.status === 'error'
                    ? '読み込めませんでした（前回の結果を使っています）'
                    : models.account?.checkedAt ? `照合済み（${dateTime(models.account.checkedAt)}）` : '未確認'}
              </p>
            )}
            {autoSync && models.account?.retired.length > 0 && (
              <p className="muted">提供終了の可能性: {models.account.retired.map((model) => model.name).join('、')}</p>
            )}
            {models.opencodeGo && (
              <p className="muted">
                OpenCode Go の一覧: {models.opencodeGo.error
                  ? '読み込めませんでした（前回の結果を使っています）'
                  : models.opencodeGo.checkedAt ? `照合済み（${dateTime(models.opencodeGo.checkedAt)}）` : '未確認'}
                {models.opencodeGo.hidden.length > 0 && <>　非表示: {models.opencodeGo.hidden.map((model) => model.name).join('、')}</>}
                {models.opencodeGo.missing?.length > 0 && <>　定義待ち: {models.opencodeGo.missing.join('、')}</>}
                {!!models.opencodeGo.unlisted?.length && <>　公式カタログ対象外: {models.opencodeGo.unlisted.join('、')}</>}
                {models.opencodeGo.definitionError && <>　公式モデル定義を更新できませんでした</>}
              </p>
            )}
            {models.models.length > 0 && (
              <ul className="custom-models">
                {models.models.map((model) => (
                  <li key={`${model.provider}/${model.id}`}>
                    <div>
                      <span>{model.name}</span>
                      <code>{model.provider} · {model.id} · {({ fetched: '自動取得', bundled: '同梱', account: 'ChatGPT アカウントの一覧', registry: 'OpenCode 公式カタログ' })[model.source]}</code>
                    </div>
                  </li>
                ))}
              </ul>
            )}
            <p className="fine-print">
              {models.checkedAt ? `モデルの最終確認: ${dateTime(models.checkedAt)}。` : ''}
              {models.lastAdded ? `前回追加: ${models.lastAdded.models.map((model) => model.name).join('、')}（${dateTime(models.lastAdded.at)}）。` : ''}
            </p>
          </details>
        </>
      )}
      {updates.checkedAt && <p className="fine-print">{dateTime(updates.checkedAt)}</p>}
    </section>
  )
}

export function AboutSettings() {
  const server = useStore((state) => state.server)
  if (!server) return null
  return (
    <div className="settings-section">
      {server.updates && <UpdatesCard updates={server.updates} />}
      <dl className="about">
        <dt>Agent Planet</dt><dd>{server.app.version}</dd>
        <dt>データフォルダ</dt><dd><code>{server.app.dataDir}</code></dd>
      </dl>
      <p className="fine-print">サンドボックスは完全な隔離ではありません。重要なリポジトリはバックアップを取ってください。</p>
    </div>
  )
}