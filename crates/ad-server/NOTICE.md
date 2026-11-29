# ad-server の出典

このクレートは次の MIT ライセンスのソフトウェアを参考にし、一部を Rust に移植しています。

| 出典 | 移植したもの |
|---|---|
| [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) `dsh-skill-filesystem` | スキルを探すフォルダと優先順位、frontmatter の読み方（`src/skills/mod.rs`） |
| DeepSeek Harness `dsh-skill`・`dsh-tool-skill` | スキル一覧と読み込んだスキルの文面、`skill` ツールの説明とエラー文、`/名前` の拾い方（`src/skills/`） |
| DeepSeek Harness `dsh-goal`・`dsh-goal-round-driver`・`dsh-tool-goal` | 目標の状態の移り方、`get_goal`・`update_goal` の説明・権限・エラー文、ラウンドと締めの文面（`src/tasks/goal.rs`） |

MIT License

Copyright (c) 2026 DeepSeek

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
