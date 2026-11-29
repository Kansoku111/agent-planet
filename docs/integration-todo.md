# 統合で残っていること（リーダー用メモ）

## 統合のときに直すこと
- ad-core: consider AssistantMessage.error_kind instead of string classification
- root Cargo.toml: move reqwest 0.12, regex to workspace deps
- rustfmt.toml at root (max_width=120)
- serde_json preserve_order at workspace
- shell: Git Bash を選ぶ設定はない（ad-sandbox は対応済み。旧版にも設定はなく、Windows は PowerShell）
- NOTICES: dsh (MIT) texts reused by ad-tools; distributed deps attribution (similar, encoding_rs, unicode-ident)
- NOTICES: crates/ad-server/NOTICE.md の 3 行（skills、goal）を THIRD_PARTY_NOTICES の DeepSeek Harness の表に足す
- ad-core: document Usage.input excludes cache; openai/chat must subtract cached
- ad-core optional: error kind + retry_after structured; compaction marker; retry/compaction AgentEvents
- flaky: ad-sandbox windows endless_output_does_not_starve_the_timeout failed once under heavy parallel build load
- MCP resources tools (list_mcp_resources etc) for Agent Desk own server
- NOTICES: dsh mcp-client MIT behaviour reuse
- openai gaps: hosted web_search, usage remaining display, image downscale, additional_tools, cache diagnostics
