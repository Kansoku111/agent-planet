# 統合で残っていること（リーダー用メモ）

## 中断時点（2026-11-29 朝）
- 第1波（spec・agent・3 プロバイダー・sandbox・tools・mcp・server 骨格）は完了・コミット済み。
- 子「server」（通常タスクの統合）と子「config」（ad-config の追加修正）は利用上限で止まった。作業ツリーに未コミットの変更が残っている（crates/ad-server/、crates/ad-config/）。再開は同じ子に send で「続けて」。
- Cargo.lock は未コミット（リーダーがコミットする）。

## 統合のときに直すこと
- chat: retries doubled with ad-agent (5) → pick one layer (prefer ad-agent, providers max_retries=0, but keep retry-after); 600s stall vs keepalive
- ad-core: consider AssistantMessage.error_kind instead of string classification
- root Cargo.toml: move reqwest 0.12, regex to workspace deps
- THIRD_PARTY_NOTICES: add pi-ai (MIT, Mario Zechner) — referenced by chat
- import: deepseek-official (Anthropic-compatible) → deepseek chat id mapping
- server: route OpenCode Go / Command Code models by API style (messages/responses/chat)
- server: model catalog (list, effort options, context, max output, prices)
- rustfmt.toml at root (max_width=120)
- ad-core: OutputSink = Box<dyn for<'a> Fn(&'a str)+Send+Sync>; fix ad-sandbox (remove unsafe any_lifetime transmute), ad-agent tests support.rs, ad-mcp tests common, ad-tools tests common
- serde_json preserve_order at workspace
- system prompt: ad_tools::prompt_guidance(name)
- ToolContext/model supports_images: replace images for non-vision models
- shell: windows_powershell 5.1 per sandbox info, per permission mode; Git Bash option
- NOTICES: dsh (MIT) texts reused by ad-tools; distributed deps attribution (similar, encoding_rs, unicode-ident)
- ad-core: document Usage.input excludes cache; openai/chat must subtract cached
- ad-core optional: error kind + retry_after structured; compaction marker; retry/compaction AgentEvents
- retry policy: ad-agent main; providers pre-stream retries max 2 honoring retry-after; ChatGPT RetryPolicy 8, 1-30s, jitter 0.2
- ad-agent: trigger compaction also on stop_reason Length + error starting context_length_exceeded: with zero output
- ModelRef.max_output real values (ChatGPT 32768)
- instructions wiring: user_files (<home>/dsh-home/AGENTS.md -> new home, ~/.agents/AGENTS.md, DSH_AGENTS_HOME), after_tool_call additions_for, forget_additions on Compacted
- NOTICES: pi (Earendil Inc.) + DeepSeek Harness MIT per crates/ad-agent/NOTICE.md
- anthropic: pass api key/workspace_id; provider id match; persist provider_state
- ad-agent gaps: pruner before compaction; ToolDecision run-outside-sandbox / PermissionOption
- flaky: ad-sandbox windows endless_output_does_not_starve_the_timeout failed once under heavy parallel build load
- images for non-vision models: replace with text (tools read + MCP) in agent/provider layer; image downscale shared with attachments
- MCP resources tools (list_mcp_resources etc) for Agent Desk own server
- NOTICES: dsh mcp-client MIT behaviour reuse
- openai gaps: hosted web_search, usage remaining display, image downscale, additional_tools, cache diagnostics
