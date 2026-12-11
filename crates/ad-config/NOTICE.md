# ad-config の出典

## 同梱データ（`data/`）

`openai-models.json` を除き、`tools/generate-data.mjs` で旧 Agent Desk のフォルダから作ったものです。

| ファイル | 出どころ |
|---|---|
| `models.json` | [pi](https://github.com/earendil-works/pi) の `@earendil-works/pi-ai` 1.5.2（MIT）にあるモデル定義（Anthropic・OpenAI Codex・OpenAI・OpenCode Go）の抜粋 |
| `openai-models.json` | OpenAI 公式の [GPT-6.3 Astra](https://developers.openai.com/api/docs/models/gpt-6.3-astra)・[GPT-6.2 Astra](https://developers.openai.com/api/docs/models/gpt-6.2-astra)・[GPT-6.2 Sol](https://developers.openai.com/api/docs/models/gpt-6.2-sol) のモデル仕様と Standard 単価（キャッシュ書き込みは30分保持、入力272,000トークン超は長文単価）。推論レベルは公式の [Reasoning models](https://developers.openai.com/api/docs/guides/reasoning) を参照 |
| `command-code-efforts.json`・`command-code-pricing.json` | 旧版の `server/` の同名ファイル。もとは Command Code の公開パッケージと一覧が示す推論レベルと料金（参照先と版は各ファイルに記載） |
| `command-code-output-limits.json` | 旧版の同名ファイル。もとは models.opencode.ai の公開レジストリが示す出力上限 |
| `deepseek-pricing.json` | 旧版の同名ファイル。もとは DeepSeek の料金ページと中国の祝日の公告（参照先は同ファイルに記載） |

`src/` は旧 Agent Desk（`server/settings.js`・`credentials.js`・`model-catalog.js`・`command-code.js`・`local-llm.js` など）の挙動を Rust に移植したものです。

## pi

pi-ai 1.5.2 の npm パッケージは MIT を宣言していますが、LICENSE ファイルを含みません。著作権表示は、旧版の `THIRD_PARTY_NOTICES.md` が pi-ai について記録したものと、現在の上流リポジトリの LICENSE にあるものを両方載せます。

MIT License

Copyright (c) 2025 Mario Zechner
Copyright (c) 2026 Earendil Inc.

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
