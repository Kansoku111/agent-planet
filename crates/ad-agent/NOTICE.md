# ad-agent の出典

このクレートは次の MIT ライセンスのソフトウェアを参考にし、一部を Rust に移植しています。

| 出典 | 移植したもの |
|---|---|
| [pi](https://github.com/badlogic/pi-mono) `packages/agent` | エージェントループの構造（`src/run.rs`・`src/tools.rs`・`src/agent.rs`） |
| pi `packages/ai/src/utils/overflow.ts`・`retry.ts` | 文脈超過と一時的エラーを見分ける文字列パターン（`src/retry.rs`） |
| [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) `dsh-compaction-basic` | 要約の指示文と要約メッセージの前置き、要約範囲の選び方（`src/compaction.rs`） |
| DeepSeek Harness `dsh-repeat-tool-reminder` | 同じツール呼び出しが続いたときの注意文（`src/repetition.rs`） |
| DeepSeek Harness `dsh-agent-instructions` | 指示ファイルの探し方・上限・モデルに渡す文面（`src/instructions.rs`） |
| DeepSeek Harness `dsh-compaction-tool-result-pruner` | 長いツール結果の削り方としきい値（`src/prune.rs`） |

`src/argument_guard.rs` は旧 Agent Desk の `server/siwc-stream-guard.js` の移植です。

## pi

MIT License

Copyright (c) 2026 Earendil Inc.

## DeepSeek Harness

MIT License

Copyright (c) 2026 DeepSeek

## MIT License の本文（両者共通）

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
