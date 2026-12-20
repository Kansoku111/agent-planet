import { useState } from 'react'
import { CheckCircle2, Loader2, RefreshCw } from 'lucide-react'
import { act, request, toast, useStore } from '../../store'
import { INSTRUCTIONS_MAX } from '../../../shared/text-limits.js'
import type { SettingsPatch } from '../../rpc-methods'
import type { LocalLlmSettings as SavedLocalLlm, LocalLlmThinking } from '../../types'

type LocalLlmPatch = NonNullable<SettingsPatch['localLlm']>

type ContextPreset = {
  id: 'light' | 'chat' | 'full'
  label: string
  values: Required<Pick<
    SavedLocalLlm,
    | 'basicTools'
    | 'builtinMcp'
    | 'externalMcp'
    | 'skillCatalog'
    | 'instructionMaxBytes'
    | 'goals'
    | 'subagents'
    | 'webSearch'
    | 'compactPrompt'
    | 'aggressivePrune'
  >>
}

const CONTEXT_PRESETS: ContextPreset[] = [
  {
    id: 'light',
    label: '軽量コーディング',
    values: {
      basicTools: true,
      builtinMcp: false,
      externalMcp: false,
      skillCatalog: false,
      instructionMaxBytes: 8_192,
      goals: false,
      subagents: false,
      webSearch: true,
      compactPrompt: true,
      aggressivePrune: true,
    },
  },
  {
    id: 'chat',
    label: 'チャット専用',
    values: {
      basicTools: false,
      builtinMcp: false,
      externalMcp: false,
      skillCatalog: false,
      instructionMaxBytes: 0,
      goals: false,
      subagents: false,
      webSearch: false,
      compactPrompt: true,
      aggressivePrune: true,
    },
  },
  {
    id: 'full',
    label: '標準（クラウドと同じ）',
    values: {
      basicTools: true,
      builtinMcp: true,
      externalMcp: true,
      skillCatalog: true,
      instructionMaxBytes: 65_536,
      goals: true,
      subagents: true,
      webSearch: true,
      compactPrompt: false,
      aggressivePrune: false,
    },
  },
]

const INSTRUCTION_BUDGETS = [
  { value: 0, label: '読み込まない' },
  { value: 4_096, label: '4 KB' },
  { value: 8_192, label: '8 KB（推奨）' },
  { value: 16_384, label: '16 KB' },
  { value: 32_768, label: '32 KB' },
  { value: 65_536, label: '64 KB（標準）' },
]

const CONTEXT_WINDOWS = [4_096, 8_192, 16_384, 32_768, 65_536, 131_072, 262_144]
const MAX_OUTPUTS = [512, 1_024, 2_048, 4_096, 8_192, 16_384, 32_768]
const TEMPERATURES = [0, 0.2, 0.4, 0.6, 0.7, 0.8, 1]

const THINKING_OPTIONS: { value: LocalLlmThinking; label: string }[] = [
  { value: 'none', label: '送信しない（サーバー既定）' },
  { value: 'reasoning-effort', label: 'reasoning_effort（OpenAI 互換）' },
  { value: 'qwen', label: 'enable_thinking（Qwen / Ollama）' },
  { value: 'qwen-chat-template', label: 'chat_template_kwargs（vLLM / llama.cpp）' },
  { value: 'deepseek', label: 'thinking（DeepSeek 形式）' },
]

function resolved(saved: SavedLocalLlm | undefined) {
  return {
    baseURL: saved?.baseURL ?? null,
    models: saved?.models ?? [],
    basicTools: saved?.basicTools ?? true,
    builtinMcp: saved?.builtinMcp ?? false,
    externalMcp: saved?.externalMcp ?? false,
    skillCatalog: saved?.skillCatalog ?? false,
    instructionMaxBytes: saved?.instructionMaxBytes ?? 8_192,
    goals: saved?.goals ?? false,
    subagents: saved?.subagents ?? false,
    webSearch: saved?.webSearch ?? true,
    compactPrompt: saved?.compactPrompt ?? true,
    aggressivePrune: saved?.aggressivePrune ?? true,
    applyPersonalize: saved?.applyPersonalize ?? false,
    customInstructions: saved?.customInstructions ?? '',
    ptcInstructions: saved?.ptcInstructions ?? '',
    contextWindow: saved?.contextWindow ?? null,
    maxOutput: saved?.maxOutput ?? null,
    thinking: saved?.thinking ?? 'none',
    supportsImages: saved?.supportsImages ?? true,
    temperature: saved?.temperature ?? null,
  }
}

function activePreset(current: ReturnType<typeof resolved>): ContextPreset['id'] | null {
  for (const preset of CONTEXT_PRESETS) {
    const match = (Object.keys(preset.values) as (keyof ContextPreset['values'])[])
      .every((key) => current[key] === preset.values[key])
    if (match) return preset.id
  }
  return null
}

function numberChoices(base: number[], current: number | null): number[] {
  if (current === null || base.includes(current)) return base
  return [...base, current].sort((a, b) => a - b)
}

function ToggleRow({ title, description, checked, onChange }: {
  title: string
  description: string
  checked: boolean
  onChange: (checked: boolean) => void
}) {
  return (
    <div className="setting compact">
      <div>
        <h4>{title}</h4>
        <p className="muted">{description}</p>
      </div>
      <label className="switch">
        <input type="checkbox" aria-label={title} checked={checked} onChange={(event) => onChange(event.target.checked)} />
        <span />
      </label>
    </div>
  )
}

function ConnectionCard() {
  const account = useStore((state) => state.server?.accounts.localLlm)
  const saved = useStore((state) => state.server?.settings.localLlm)
  const [url, setUrl] = useState(saved?.baseURL ?? '')
  const [key, setKey] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [forgotKey, setForgotKey] = useState(false)

  const connect = async () => {
    setBusy(true)
    setError(null)
    setForgotKey(false)
    try {
      const result = await request<{ models: { id: string }[]; forgotKey?: boolean }>('localLlm.set', { baseURL: url, key })
      setKey('')
      setForgotKey(Boolean(result.forgotKey))
      toast(`ローカル LLM のモデルを ${result.models.length} 件読み込みました`, 'success')
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    }
    setBusy(false)
  }

  return (
    <section className="account-card">
      <div className="account-head">
        <div>
          <h3>接続</h3>
          <p className="muted">Ollama・LM Studio・vLLM・llama.cpp などの OpenAI 互換サーバー</p>
        </div>
        {account?.configured && <span className="badge success"><CheckCircle2 size={12} /> 接続済み</span>}
      </div>
      {account?.configured && saved && (
        <div className="account-row">
          <div className="local-models">{saved.models.map((model) => <code key={model.id}>{model.id}</code>)}</div>
          <button type="button" className="button" disabled={busy} onClick={() => void act('localLlm.remove')}>削除</button>
        </div>
      )}
      <form
        className="inline-form wrap"
        onSubmit={(event) => {
          event.preventDefault()
          void connect()
        }}
      >
        <input
          className="local-llm-url"
          value={url}
          onChange={(event) => setUrl(event.target.value)}
          placeholder="http://localhost:11434/v1"
          aria-label="ローカル LLM の URL"
        />
        <input
          type="password"
          autoComplete="off"
          value={key}
          onChange={(event) => setKey(event.target.value)}
          placeholder={account?.keyed ? account.masked ?? 'API キー' : 'API キー（任意）'}
          aria-label="ローカル LLM の API キー"
        />
        <button type="submit" className="button primary" disabled={!url.trim() || busy}>
          {busy ? <Loader2 size={14} className="spin" /> : <RefreshCw size={14} />} {account?.configured ? '再読み込み' : '接続'}
        </button>
      </form>
      {error && <p className="form-error">{error}</p>}
      {forgotKey && (
        <p className="form-warning" role="alert">
          保存していた API キーは別の接続先のものだったため、送らずに削除しました。この接続先にキーが必要なら、入力して「再読み込み」を押してください。
        </p>
      )}
    </section>
  )
}

function LocalInstructionsCard({ saved, applyPersonalize, onTogglePersonalize }: {
  saved: string
  applyPersonalize: boolean
  onTogglePersonalize: (checked: boolean) => void
}) {
  return (
    <section className="account-card">
      <div className="account-head">
        <div>
          <h3>パーソナライズ</h3>
          <p className="muted">ローカル LLM のターンだけに適用される指示を管理します。</p>
        </div>
      </div>
      <ToggleRow
        title="「パーソナライズ」のカスタム指示を適用する"
        description="オフにすると、クラウド向けの長いカスタム指示をローカル LLM に渡しません。"
        checked={applyPersonalize}
        onChange={onTogglePersonalize}
      />
      <LocalInstructionsField
        field="customInstructions"
        title="ローカル LLM 専用の追加指示"
        note="短く簡潔なルールを書くと、小規模モデルでもコンテキストを圧迫しません。"
        placeholder="例: 簡潔に日本語で答えてください。"
        saved={saved}
      />
    </section>
  )
}

function PtcInstructionsCard({ saved }: { saved: string }) {
  return (
    <section className="account-card">
      <div className="account-head">
        <div>
          <h3>PTC</h3>
          <p className="muted">PTC（js ツール）を使うターンだけに入ります。チームの子にも渡ります。</p>
        </div>
      </div>
      <LocalInstructionsField
        field="ptcInstructions"
        title="PTC のときの指示"
        note="js ツールの説明のすぐ後に入ります。"
        placeholder="例: 次に読むファイルが分かっているときは、1回の js でまとめて読む。"
        saved={saved}
      />
    </section>
  )
}

function LocalInstructionsField({ field, title, note, placeholder, saved }: {
  field: 'customInstructions' | 'ptcInstructions'
  title: string
  note: string
  placeholder: string
  saved: string
}) {
  const [draft, setDraft] = useState(saved)
  const [base, setBase] = useState(saved)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)
  if (saved !== base) {
    setBase(saved)
    if (draft === base) setDraft(saved)
  }
  const dirty = draft !== saved
  const tooLong = draft.length > INSTRUCTIONS_MAX

  const save = async () => {
    setSaving(true)
    setError(null)
    try {
      await request('settings.update', { patch: { localLlm: { [field]: draft } } })
      toast(draft.trim() ? `${title}を保存しました` : `${title}を消去しました`, 'success')
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    }
    setSaving(false)
  }

  return (
    <>
      <div className="local-llm-field">
        <h4>{title}</h4>
        <p className="muted">{note}</p>
      </div>
      <textarea
        className="instructions-input local-llm-instructions"
        value={draft}
        onChange={(event) => setDraft(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === 'Enter' && (event.ctrlKey || event.metaKey) && dirty && !tooLong && !saving) {
            event.preventDefault()
            void save()
          }
        }}
        placeholder={placeholder}
        aria-label={title}
        rows={4}
        spellCheck={false}
      />
      <div className="instructions-footer">
        <span className={tooLong ? 'form-error' : 'fine-print'}>
          {draft.length.toLocaleString()} / {INSTRUCTIONS_MAX.toLocaleString()} 文字
        </span>
        <div className="instructions-actions">
          {dirty && (
            <button type="button" className="button" onClick={() => setDraft(saved)} disabled={saving}>
              元に戻す
            </button>
          )}
          <button type="button" className="button primary" onClick={() => void save()} disabled={!dirty || tooLong || saving}>
            {saving && <Loader2 size={14} className="spin" />} 保存
          </button>
        </div>
      </div>
      {error && <p className="form-error">{error}</p>}
    </>
  )
}

export function LocalLlmSettings() {
  const saved = useStore((state) => state.server?.settings.localLlm)
  const settingsLoaded = useStore((state) => Boolean(state.server?.settings))
  if (!settingsLoaded) return null

  const current = resolved(saved)
  const presetId = activePreset(current)
  const update = (patch: LocalLlmPatch) => void act('settings.update', { patch: { localLlm: patch } })

  const instructionOptions = INSTRUCTION_BUDGETS.some((entry) => entry.value === current.instructionMaxBytes)
    ? INSTRUCTION_BUDGETS
    : [...INSTRUCTION_BUDGETS, { value: current.instructionMaxBytes, label: `${current.instructionMaxBytes.toLocaleString()} B` }]
      .sort((a, b) => a.value - b.value)

  const contextOptions = numberChoices(CONTEXT_WINDOWS, current.contextWindow)
  const outputOptions = numberChoices(MAX_OUTPUTS, current.maxOutput)
  const tempOptions = numberChoices(TEMPERATURES, current.temperature)

  return (
    <div className="settings-section">
      <ConnectionCard />

      <section className="account-card">
        <div className="account-head">
          <div>
            <h3>コンテキストとツール</h3>
            <p className="muted">ローカル LLM を選んだターンにだけ効きます。次の送信から反映されます。</p>
          </div>
        </div>
        <div className="segmented local-llm-presets" role="group" aria-label="コンテキストのプリセット">
          {CONTEXT_PRESETS.map((preset) => (
            <button
              key={preset.id}
              type="button"
              className={presetId === preset.id ? 'on' : ''}
              onClick={() => update(preset.values)}
            >
              {preset.label}
            </button>
          ))}
        </div>
        <ToggleRow
          title="基本ツール"
          description="ファイルの読み書き・検索・シェル。オフにするとツールなしの純チャットになります。"
          checked={current.basicTools}
          onChange={(basicTools) => update({ basicTools })}
        />
        <ToggleRow
          title="組み込み MCP（ブラウザ・デスクトップ・画像・履歴）"
          description="一般設定でオンの組み込み MCP と拡張ツールを渡します（ツール定義が大きめです）。"
          checked={current.builtinMcp}
          onChange={(builtinMcp) => update({ builtinMcp })}
        />
        <ToggleRow
          title="外部 MCP サーバー"
          description="mcp.json で登録した MCP サーバーのツールと指示を渡します。"
          checked={current.externalMcp}
          onChange={(externalMcp) => update({ externalMcp })}
        />
        <ToggleRow
          title="Skills カタログ"
          description="スキル一覧をシステムプロンプトへ載せます。オフでも /スキル名 の直接指定は使えます。"
          checked={current.skillCatalog}
          onChange={(skillCatalog) => update({ skillCatalog })}
        />
        <div className="setting compact local-llm-select-row">
          <div>
            <h4>指示ファイル（AGENTS.md / CLAUDE.md）</h4>
            <p className="muted">プロジェクトやユーザー全体の指示ファイルを読む上限です。</p>
          </div>
          <select
            data-no-wheel
            aria-label="指示ファイルの上限"
            value={String(current.instructionMaxBytes)}
            onChange={(event) => update({ instructionMaxBytes: Number(event.target.value) })}
          >
            {instructionOptions.map((option) => (
              <option key={option.value} value={String(option.value)}>{option.label}</option>
            ))}
          </select>
        </div>
        <ToggleRow
          title="目標（/goal）"
          description="get_goal / update_goal ツールと目標用ガイダンスを渡します。"
          checked={current.goals}
          onChange={(goals) => update({ goals })}
        />
        <ToggleRow
          title="サブエージェント"
          description="サブエージェントの起動ツールとガイダンスを渡します。"
          checked={current.subagents}
          onChange={(subagents) => update({ subagents })}
        />
        <ToggleRow
          title="Web 検索"
          description="ChatGPT 利用枠の web_search ツールを渡します。"
          checked={current.webSearch}
          onChange={(webSearch) => update({ webSearch })}
        />
        <ToggleRow
          title="簡潔なシステムプロンプト"
          description="長いツール説明を省き、必要最小限のシステムプロンプトに抑えます。"
          checked={current.compactPrompt}
          onChange={(compactPrompt) => update({ compactPrompt })}
        />
        <ToggleRow
          title="ツール結果を強めに切り詰める"
          description="長いコマンド出力やファイル読み込み結果を早めに省略してコンテキストを保ちます。"
          checked={current.aggressivePrune}
          onChange={(aggressivePrune) => update({ aggressivePrune })}
        />
      </section>

      <LocalInstructionsCard
        saved={current.customInstructions}
        applyPersonalize={current.applyPersonalize}
        onTogglePersonalize={(applyPersonalize) => update({ applyPersonalize })}
      />

      <PtcInstructionsCard saved={current.ptcInstructions} />

      <section className="account-card">
        <div className="account-head">
          <div>
            <h3>モデルと推論</h3>
            <p className="muted">サーバーが返さない値の補完や、推論パラメータの形式を合わせます。</p>
          </div>
        </div>
        <div className="setting compact local-llm-select-row">
          <div>
            <h4>コンテキスト長</h4>
            <p className="muted">サーバーの申告値が上限です。自動で不明な場合は 32,768 を使います。</p>
          </div>
          <select
            data-no-wheel
            aria-label="コンテキスト長"
            value={current.contextWindow === null ? '' : String(current.contextWindow)}
            onChange={(event) => {
              const contextWindow = event.target.value ? Number(event.target.value) : null
              const patch: LocalLlmPatch = { contextWindow }
              if (contextWindow !== null && current.maxOutput !== null && current.maxOutput > contextWindow) {
                patch.maxOutput = null
              }
              update(patch)
            }}
          >
            <option value="">自動</option>
            {contextOptions.map((size) => (
              <option key={size} value={String(size)}>{size.toLocaleString()}</option>
            ))}
          </select>
        </div>
        <div className="setting compact local-llm-select-row">
          <div>
            <h4>最大出力トークン数</h4>
            <p className="muted">自動ではサーバーの出力上限を優先し、未指定ならコンテキスト長の 1/4（最大 32,768）を使います。</p>
          </div>
          <select
            data-no-wheel
            aria-label="最大出力トークン数"
            value={current.maxOutput === null ? '' : String(current.maxOutput)}
            onChange={(event) => update({ maxOutput: event.target.value ? Number(event.target.value) : null })}
          >
            <option value="">自動</option>
            {outputOptions
              .filter((limit) => current.contextWindow === null || limit <= current.contextWindow)
              .map((limit) => (
                <option key={limit} value={String(limit)}>{limit.toLocaleString()}</option>
              ))}
          </select>
        </div>
        <div className="setting compact local-llm-select-row">
          <div>
            <h4>推論（Thinking）パラメータ</h4>
            <p className="muted">モデルやサーバーに合わせて送信形式を選びます。</p>
          </div>
          <select
            data-no-wheel
            aria-label="推論パラメータ"
            value={current.thinking}
            onChange={(event) => update({ thinking: event.target.value as LocalLlmThinking })}
          >
            {THINKING_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>{option.label}</option>
            ))}
          </select>
        </div>
        <ToggleRow
          title="画像入力を送る"
          description="画像非対応のモデルでエラーになるときはオフにしてください。"
          checked={current.supportsImages}
          onChange={(supportsImages) => update({ supportsImages })}
        />
        <div className="setting compact local-llm-select-row">
          <div>
            <h4>Temperature</h4>
            <p className="muted">応答のランダムさです。自動はサーバーの既定値に任せます。</p>
          </div>
          <select
            data-no-wheel
            aria-label="Temperature"
            value={current.temperature === null ? '' : String(current.temperature)}
            onChange={(event) => update({ temperature: event.target.value === '' ? null : Number(event.target.value) })}
          >
            <option value="">自動</option>
            {tempOptions.map((temp) => (
              <option key={temp} value={String(temp)}>{temp.toFixed(1)}</option>
            ))}
          </select>
        </div>
      </section>
    </div>
  )
}
