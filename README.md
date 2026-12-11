# Agent Planet

AI エージェントのタスクやチームを並べて動かす Windows 向けのデスクトップアプリです。ChatGPT（Codex）、Claude Code、Antigravity、API キー（Anthropic・OpenAI・DeepSeek など）で動きます。[Agent Desk](https://github.com/Kansoku111/agent-desk) を Rust で作り直したものです（開発中）。

## 必要なもの

- Windows 10 / 11（x64）と Microsoft Edge
- Node.js 22.19 以上
- Rust（stable）

## 入れ方

```
npm ci
npm run shortcut
```

画面と本体をビルドし、スタートメニューに「Agent Planet」を作ります。起動はそこから（または `AgentPlanet.cmd`）。

起動・更新・スマホから使う設定は [docs/operations.md](docs/operations.md)、計画は [docs/plan.md](docs/plan.md)。

## ライセンス

MIT（[LICENSE](LICENSE)）。取り込んだ他のソフトウェアは [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
