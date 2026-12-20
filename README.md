# Agent Planet

AI エージェントのタスクやチームを並べて動かす Windows 向けのデスクトップアプリです。ChatGPT（Codex）、Claude Code、Antigravity、API キー（Anthropic・OpenAI・DeepSeek など）で動きます。[Agent Desk](https://github.com/Kansoku111/agent-desk) を Rust で作り直したものです（開発中）。

## 必要なもの

- Windows 10 / 11（x64）と Microsoft Edge
- Node.js 22.19 以上（Codex（GP）や内蔵ツールを使う場合。初回起動時に必要なパッケージを自動で入れます）

エージェントが操作するブラウザーは「設定 → 一般 → 操作ブラウザ」で Brave・Chrome・Edge から選べます。自動は Chrome → Edge → Brave の順です。普段使いと別のプロファイルを使用し、通常の 26 操作は Rust で実行します。[Agent Planet Browser の仕様・検証結果](docs/agent-planet-browser.md)

## 入れ方（配布 zip）

1. [Releases](https://github.com/Kansoku111/agent-planet/releases) から `AgentPlanet-<版>-windows-x64.zip` をダウンロードして展開します。
2. `AgentPlanet.cmd` を開いて起動します。

スタートメニューにショートカットを作るには、展開したフォルダで次を実行します。

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install-shortcut.ps1
```

配布 zip から入れた場合、新しい版が出ると「設定 → 情報」からアプリ内で更新できます。

## ソースからビルドする

Rust（stable）と Node.js 22.19 以上が必要です。

```
npm ci
npm run shortcut
```

画面と本体をビルドし、スタートメニューに「Agent Planet」を作ります。起動はそこから（または `AgentPlanet.cmd`）。

起動・更新・スマホから使う設定は [docs/operations.md](docs/operations.md)、計画は [docs/plan.md](docs/plan.md)。

## ライセンス

MIT（[LICENSE](LICENSE)）。取り込んだ他のソフトウェアは [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)（配布 zip には依存ライブラリのライセンス一覧 `THIRD_PARTY_LICENSES.md` も含まれます）。
