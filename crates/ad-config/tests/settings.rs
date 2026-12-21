use std::path::Path;

use ad_config::settings::{SETTINGS_FILE, Settings, SettingsError, SettingsStore};
use ad_core::PermissionMode;
use serde_json::{Value, json};

fn open(home: &Path) -> (SettingsStore, Option<ad_config::settings::Recovery>) {
    SettingsStore::open(home, Settings::for_new_install(&home.join("my-pc"))).unwrap()
}

fn saved(home: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(home.join(SETTINGS_FILE)).unwrap()).unwrap()
}

fn files(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(home)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_new_install_has_the_old_apps_shape() {
    let home = tempfile::tempdir().unwrap();
    let (store, recovery) = open(home.path());
    assert_eq!(recovery, None);
    assert!(files(home.path()).is_empty(), "reading writes nothing");
    let value = serde_json::to_value(&*store.get()).unwrap();
    for key in [
        "theme",
        "usageCurrency",
        "usdJpyRate",
        "defaultModel",
        "defaultEffort",
        "defaultPermissionMode",
        "defaultToolMode",
        "codexDefaults",
        "agyDefaults",
        "sideChatChoices",
        "workspaces",
        "hiddenProjects",
        "lastWorkspace",
        "notifications",
        "anthropicWorkspaceId",
        "modelVisibility",
        "providerVisibility",
        "browserTool",
        "browserHeadless",
        "browserKind",
        "desktopTool",
        "imageTool",
        "historyTool",
        "claudeCodeMode",
        "projectNames",
        "projectColors",
        "skillButtons",
        "contextLimits",
        "taskPresets",
        "subagentsEnabled",
        "subagentRoutes",
        "modelAutoUpdate",
        "remoteAccess",
        "customInstructionItems",
        "localLlm",
        "commandCodeZdr",
        "agentTeams",
        "tmParentHarness",
        "tmChildHarness",
        "tmParentHarnessEnabled",
        "tmChildHarnessEnabled",
    ] {
        assert!(value.get(key).is_some(), "{key}");
    }
    assert_eq!(value["theme"], "dark");
    assert_eq!(value["usageCurrency"], "USD");
    assert_eq!(value["defaultPermissionMode"], "workspace-write");
    assert_eq!(value["localLlm"]["baseURL"], Value::Null);
    assert_eq!(value["localLlm"]["models"], json!([]));
    assert_eq!(value["localLlm"]["basicTools"], true);
    assert_eq!(value["localLlm"]["builtinMcp"], false);
    assert_eq!(value["localLlm"]["externalMcp"], false);
    assert_eq!(value["localLlm"]["skillCatalog"], false);
    assert_eq!(value["localLlm"]["instructionMaxBytes"], 8192);
    assert_eq!(value["localLlm"]["goals"], false);
    assert_eq!(value["localLlm"]["subagents"], false);
    assert_eq!(value["localLlm"]["webSearch"], true);
    assert_eq!(value["localLlm"]["compactPrompt"], true);
    assert_eq!(value["localLlm"]["aggressivePrune"], true);
    assert_eq!(value["localLlm"]["applyPersonalize"], false);
    assert_eq!(value["localLlm"]["customInstructions"], "");
    assert_eq!(value["localLlm"]["thinking"], "none");
    assert_eq!(value["localLlm"]["supportsImages"], true);
    assert_eq!(value["localLlm"]["temperature"], Value::Null);
    assert_eq!(
        value["contextLimits"],
        json!({"openai-codex": null, "anthropic": null})
    );
    assert_eq!(
        value["subagentRoutes"]["cl"],
        json!({"target": "cl", "model": null, "effort": null})
    );
    assert_eq!(value["agentTeams"]["toolMode"], "native");
    assert_eq!(value["agentTeams"]["models"], json!([]));
    assert_eq!(value["agentTeams"]["maxChildren"], 6);
    assert_eq!(value["projectColors"].as_object().unwrap().len(), 1);
}

#[test]
fn browser_product_is_saved_and_validated() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    assert_eq!(store.get().browser_kind.as_str(), "auto");
    store.update(&json!({"browserKind":"brave"})).unwrap();
    assert!(store.update(&json!({"browserKind":"../../other"})).is_err());
    assert_eq!(open(home.path()).0.get().browser_kind.as_str(), "brave");
}

#[test]
fn updates_are_saved_and_read_back() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let base = serde_json::to_value(&store.get().custom_instruction_items).unwrap();
    let change = store
        .update(&json!({
            "theme": "light",
            "defaultModel": r#"["deepseek-official","deepseek-v4-pro"]"#,
            "defaultPermissionMode": "danger-full-access",
            "usageCurrency": "JPY", "usdJpyRate": 150,
            "contextLimits": {"anthropic": 200000},
            "modelVisibility": {r#"["anthropic","claude-opus-5"]"#: false, "agy:gemini-4-neon": false},
            "skillButtons": ["review", "docs"],
            "customInstructionItemsBase": base,
            "customInstructionItems": [{"id": "a", "title": " 題 ", "body": "本文", "enabled": true,
                "targets": {"rpi": true, "claude": false}},
                {"id": "b", "title": "AG", "body": "AGY だけ", "enabled": true,
                "targets": {"rpi": false, "claude": false, "agy": true}}],
            "localLlm": {"baseURL": "http://127.0.0.1:11434/v1/", "models": [{"id": "qwen3:8b", "contextWindow": 8000}]},
            "customModelsBase": [],
            "customModels": [{"id": "opus-local", "name": " 指揮と実装 ",
                "orchestrator": r#"["deepseek-official","deepseek-v4-pro"]"#, "orchestratorEffort": "high",
                "worker": r#"["local-llm","qwen3:8b"]"#, "checkCommand": " npm test "},
                {"id": "cross", "name": "他のハーネス", "maxCalls": 6, "maxRevisions": 0,
                "orchestrator": "agy:gemini-4-neon-high", "worker": "claude:opus"}],
            "agentTeams": {"maxChildren": 3, "models": [{"provider": "deepseek", "model": "deepseek-flash", "effort": null}]},
            "subagentRoutes": {"cl": {"target": "gp", "model": "codex:gpt-6-luna", "effort": "low"},
                "rpi": {"target": "agy", "model": "agy:gemini-4-neon-high"}},
            "taskPresets": {"reviewAgy": {"model": "agy:gemini-4-neon-high", "effort": null},
                "reviewRpi": {"model": r#"["openai-codex","gpt-6-luna"]"#, "effort": "high"}},
            "tmChildHarness": "短く",
            "sideChatChoices": {"thread": {"model": r#"["deepseek-official","deepseek-v4-pro"]"#, "effort": "high"},
                "team": {"model": r#"["deepseek-official","deepseek-v4-pro"]"#, "effort": "low"},
                "terminal": {"model": "opus", "effort": null}, "agy": {"model": "gemini-4-neon-high", "effort": null}},
            "unknownKey": 1,
        }))
        .unwrap();
    assert_eq!(change.previous.agent_teams.max_children, 6);
    assert_eq!(change.current.agent_teams.max_children, 3);

    let (reopened, recovery) = open(home.path());
    assert_eq!(recovery, None);
    assert_eq!(*reopened.get(), *store.get());
    let settings = reopened.get();
    assert_eq!(
        settings.model_visibility.get("agy:gemini-4-neon"),
        Some(&false)
    );
    assert_eq!(
        settings.default_model.as_deref(),
        Some(r#"["deepseek","deepseek-v4-pro"]"#)
    );
    assert_eq!(settings.default_permission_mode, PermissionMode::FullAccess);
    assert_eq!(settings.context_limits.anthropic, Some(200_000));
    assert_eq!(settings.custom_instruction_items[0].title, "題");
    assert_eq!(settings.custom_instructions(false, None), "本文");
    assert_eq!(settings.custom_instructions(true, None), "");
    // An instruction without the target (older windows) is not Antigravity's.
    assert_eq!(settings.agy_instructions(None), "AGY だけ");
    // Nor kept to any model.
    assert!(settings.custom_instruction_items[0].models.is_empty());
    assert_eq!(
        settings.local_llm.base_url.as_deref(),
        Some("http://127.0.0.1:11434/v1")
    );
    let custom = settings.custom_model("custom:opus-local").unwrap();
    assert_eq!(custom.name, "指揮と実装");
    assert_eq!(custom.orchestrator_effort, "high");
    assert_eq!(custom.orchestrator, r#"["deepseek","deepseek-v4-pro"]"#);
    assert_eq!(
        (
            custom.max_calls,
            custom.max_revisions,
            custom.check_command.as_str()
        ),
        (30, 3, "npm test")
    );
    let cross = settings.custom_model("custom:cross").unwrap();
    assert!(cross.orchestrator_effort.is_empty());
    assert_eq!((cross.max_calls, cross.max_revisions), (6, 0));
    let legacy: ad_config::settings::CustomModel = serde_json::from_value(json!({
        "id": "old", "name": "Old", "orchestrator": "claude:opus", "worker": "claude:haiku", "maxCalls": 6
    })).unwrap();
    assert_eq!((legacy.max_calls, legacy.max_revisions), (6, 3));
    assert_eq!(
        (cross.orchestrator.as_str(), cross.worker.as_str()),
        ("agy:gemini-4-neon-high", "claude:opus")
    );
    assert_eq!(settings.agent_teams.models[0].model, "deepseek-flash");
    assert_eq!(settings.subagent_routes.cl.target, "gp");
    assert_eq!(settings.subagent_routes.rpi.target, "agy");
    assert_eq!(
        settings.task_presets["reviewAgy"].model.as_deref(),
        Some("agy:gemini-4-neon-high")
    );
    assert_eq!(
        settings.task_presets["reviewRpi"].effort.as_deref(),
        Some("high")
    );
    let side = &settings.side_chat_choices;
    assert_eq!(
        side["thread"].model.as_deref(),
        Some(r#"["deepseek","deepseek-v4-pro"]"#)
    );
    assert_eq!(
        side["team"].model.as_deref(),
        Some(r#"["deepseek","deepseek-v4-pro"]"#)
    );
    assert_eq!(side["team"].effort.as_deref(), Some("low"));
    assert_eq!(side["terminal"].model.as_deref(), Some("opus"));
    assert_eq!(side["terminal"].effort, None);
    assert_eq!(side["agy"].model.as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(side["agy"].effort, None);
    assert!(!side.contains_key("codex"));
    assert!(settings.other.is_empty(), "unknown patch keys are ignored");
    assert_eq!(
        files(home.path()),
        [SETTINGS_FILE],
        "no temporary files left"
    );
    assert_eq!(saved(home.path())["usageCurrency"], "JPY");
}

#[test]
fn provider_visibility_merges_without_rewriting_saved_models() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let model = r#"["opencode-go","deepseek-v4-pro"]"#;
    store
        .update(
            &json!({"defaultModel": model, "modelVisibility": {model: false},
        "contextLimits": {"models": {model: 272000}}}),
        )
        .unwrap();
    let original = store.get();
    for patch in [
        json!({"opencode-go": false}),
        json!({"command-code": false}),
        json!({"opencode-go": true}),
    ] {
        store.update(&json!({"providerVisibility": patch})).unwrap();
    }
    let restored = open(home.path()).0.get();
    assert!(restored.provider_visibility["opencode-go"]);
    assert!(!restored.provider_visibility["command-code"]);
    assert_eq!(restored.default_model, original.default_model);
    assert_eq!(restored.model_visibility, original.model_visibility);
    assert_eq!(restored.context_limits, original.context_limits);
}

#[test]
fn a_rejected_update_changes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    store.update(&json!({"theme": "light"})).unwrap();
    let before = std::fs::read(home.path().join(SETTINGS_FILE)).unwrap();
    for (patch, message) in [
        (
            json!({"providerVisibility": {"codex": false}}),
            "表示設定のプロバイダーが不正です",
        ),
        (
            json!({"providerVisibility": {"deepseek": 1}}),
            "providerVisibility の値 は boolean で指定してください",
        ),
        (
            json!({"theme": "system", "contextLimits": {"anthropic": 1}}),
            "選べないコンテキストサイズです",
        ),
        (
            json!({"contextLimits": {"models": {r#"["opencode-go","deepseek-v4-pro"]"#: 999}}}),
            "選べないコンテキストサイズです",
        ),
        (
            json!({"contextLimits": {"models": {"codex:gpt-6-luna": 128000}}}),
            "Rpi のモデルを指定してください",
        ),
        (
            json!({"usageCurrency": "JPY"}),
            "JPY表示には1 USDあたりの円を設定してください",
        ),
        (
            json!({"customInstructionItems": [], "customInstructionItemsBase": [1]}),
            "別の画面で更新されました",
        ),
        (
            json!({"customModels": [], "customModelsBase": [1]}),
            "別の画面で更新されました",
        ),
        (
            json!({"customModelsBase": [], "customModels": [{"id": "A b", "name": "x",
                "orchestrator": r#"["anthropic","o"]"#, "worker": r#"["local-llm","w"]"#}]}),
            "IDが不正です",
        ),
        (
            json!({"customModelsBase": [], "customModels": [
                {"id": "a", "name": "同じ", "orchestrator": r#"["anthropic","o"]"#, "worker": r#"["local-llm","w"]"#},
                {"id": "b", "name": "同じ", "orchestrator": r#"["anthropic","o"]"#, "worker": r#"["local-llm","w"]"#}]}),
            "すでにあります",
        ),
        (
            json!({"customModelsBase": [], "customModels": [{"id": "a", "name": "x",
                "orchestrator": "custom:b", "worker": r#"["local-llm","w"]"#}]}),
            "指揮役を選んでください",
        ),
        (
            json!({"customModelsBase": [], "customModels": [{"id": "a", "name": "x",
                "orchestrator": "claude:opus", "orchestratorEffort": "x".repeat(101), "worker": "claude:haiku"}]}),
            "指揮役の推論レベルが不正です",
        ),
        (
            json!({"customModelsBase": [], "customModels": [{"id": "a", "name": "x",
                "orchestrator": r#"["anthropic","o"]"#, "worker": "claude:"}]}),
            "作業役を選んでください",
        ),
        (
            json!({"customModelsBase": [], "customModels": [{"id": "a", "name": "x",
                "orchestrator": r#"["anthropic","o"]"#, "worker": r#"["local-llm","w"]"#, "maxCalls": 31}]}),
            "上限回数は 1〜30 回です",
        ),
        (
            json!({"customModelsBase": [], "customModels": [{"id": "a", "name": "x",
                "orchestrator": "claude:opus", "worker": "claude:haiku", "maxRevisions": 30}]}),
            "差し戻し上限は 0〜29 回です",
        ),
        (
            json!({"notifications": "yes"}),
            "notifications は boolean で指定してください",
        ),
        (
            json!({"agentTeams": {"maxChildren": 25}}),
            "子の上限は 1〜24 で指定してください",
        ),
        (
            json!({"agentTeams": {"models": [{"provider": "openscale", "model": "m", "effort": null}]}}),
            "OpenScale は廃止されました",
        ),
        (
            json!({"agentTeams": {"leaderProvider": "deepseek"}}),
            "リーダーのプロバイダーとモデルが一致しません",
        ),
        (
            json!({"skillButtons": ["a", "a"]}),
            "同じ skill が重複しています",
        ),
        (
            json!({"localLlm": {"baseURL": "ftp://x", "models": []}}),
            "http",
        ),
        (
            json!({"subagentRoutes": {"gp": {"model": "claude:opus"}}}),
            "この種類では使えないモデルです",
        ),
        (
            json!({"subagentRoutes": {"rpi": {"target": "agy", "model": "claude:opus"}}}),
            "この種類では使えないモデルです",
        ),
        (
            json!({"taskPresets": {"reviewAgy": {"model": "claude:opus"}}}),
            "選択したハーネスのモデルを指定してください",
        ),
        (
            json!({"taskPresets": {"reviewRpi": {"model": "claude:opus"}}}),
            "選択したハーネスのモデルを指定してください",
        ),
        (
            json!({"customInstructions": "x"}),
            "カスタム指示の設定形式が変わりました",
        ),
        (
            json!({"tmChildHarness": "あ".repeat(2001)}),
            "2,000 文字までです",
        ),
        (
            json!({"sideChatChoices": {"agent": {"model": "x"}}}),
            "サイドチャットのモデル・推論設定が不正です",
        ),
        (
            json!({"sideChatChoices": {"codex": {"model": 1}}}),
            "サイドチャットのモデル・推論設定が不正です",
        ),
        (json!([1]), "patch はオブジェクトで指定してください"),
    ] {
        match store.update(&patch) {
            Err(SettingsError::Invalid(text)) => {
                assert!(text.contains(message), "{text} / {message}")
            }
            other => panic!("{patch} was not rejected: {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read(home.path().join(SETTINGS_FILE)).unwrap(),
        before
    );
    assert_eq!(store.get().theme, ad_config::settings::Theme::Light);
}

#[test]
fn an_old_save_is_moved_to_the_current_keys() {
    let home = tempfile::tempdir().unwrap();
    let old = json!({
        "customInstructions": "いつも日本語", "customInstructionsEnabled": false,
        "fastMode": {"anthropic": true}, "checkpoints": true, "observerModel": {"model": "x", "effort": null},
        "browserBackend": "browser-use",
        "usageFallbackRoutes": [{"model": "claude:opus", "effort": ""}],
        "abParentHarness": "a", "ecoChildHarness": "b", "ecoChildHarnessEnabled": true,
        "favoriteSkills": {"b": true, "a": true, "c": false},
        "subagentModels": {"openai-codex": "gpt-6-luna"}, "subagentEfforts": {"openai-codex": "low"},
        "defaultModel": r#"["deepseek-official","deepseek-flash"]"#,
        "modelVisibility": {r#"["deepseek-official","deepseek-flash"]"#: false},
        "taskPresets": {"delegate": {"model": r#"["deepseek-official","deepseek-v4-pro"]"#, "effort": "high"}},
        "defaultPermissionMode": "chat-web",
        "codexDefaults": {"model": "gpt-6-luna", "effort": "low", "permissionMode": "chat-web"},
        "agentTeams": {"toolMode": "ptc", "openscale": {"enabled": true}, "leader": {"model": "sonnet"}},
        "teamPolicies": [{"name": "方針", "text": "短く"}],
        "fastModePeriods": {"anthropic": []},
        "somethingNewer": {"kept": true},
    });
    std::fs::write(home.path().join(SETTINGS_FILE), old.to_string()).unwrap();
    let (store, recovery) = open(home.path());
    assert_eq!(recovery, None);
    let settings = store.get();
    let item = &settings.custom_instruction_items[0];
    assert_eq!(
        (item.id.as_str(), item.title.as_str(), item.enabled),
        ("legacy", "既存のカスタム指示", false)
    );
    assert_eq!(settings.skill_buttons.len(), 2);
    assert_eq!(
        settings.subagent_routes.rpi.model.as_deref(),
        Some(r#"["openai-codex","gpt-6-luna"]"#)
    );
    assert_eq!(settings.subagent_routes.cl.target, "rpi");
    assert_eq!(
        settings.default_model.as_deref(),
        Some(r#"["deepseek","deepseek-flash"]"#)
    );
    assert_eq!(
        settings
            .model_visibility
            .get(r#"["deepseek","deepseek-flash"]"#),
        Some(&false)
    );
    assert_eq!(
        settings.task_presets["delegate"].model.as_deref(),
        Some(r#"["deepseek","deepseek-v4-pro"]"#)
    );
    // A removed mode never widens permissions.
    assert_eq!(settings.default_permission_mode, PermissionMode::ReadOnly);
    assert_eq!(
        settings.codex_defaults.as_ref().unwrap().permission_mode,
        PermissionMode::ReadOnly
    );
    // The old app ran a team's own tasks with PTC when its settings said so; so does this one.
    assert_eq!(settings.agent_teams.tool_mode, "ptc");
    assert_eq!(settings.agent_teams.retired_providers, ["openscale"]);
    assert_eq!(settings.agent_teams.leader.model.as_deref(), Some("sonnet"));
    assert_eq!(settings.agent_teams.max_children, 6);
    assert_eq!(settings.tm_parent_harness, "短く");

    store.update(&json!({"notifications": false})).unwrap();
    let written = saved(home.path());
    for dropped in [
        "customInstructions",
        "customInstructionsEnabled",
        "fastMode",
        "checkpoints",
        "observerModel",
        "browserBackend",
        "usageFallbackRoutes",
        "abParentHarness",
        "ecoChildHarness",
        "ecoChildHarnessEnabled",
        "favoriteSkills",
        "subagentModels",
        "subagentEfforts",
    ] {
        assert!(written.get(dropped).is_none(), "{dropped}");
    }
    assert_eq!(written["somethingNewer"], json!({"kept": true}));
    assert_eq!(written["fastModePeriods"], json!({"anthropic": []}));
    assert_eq!(written["teamPolicies"][0]["text"], "短く");
}

#[test]
fn a_damaged_file_is_set_aside_before_defaults_are_used() {
    for damaged in [
        vec![0u8; 512],
        Vec::new(),
        b"[1,2]".to_vec(),
        b"{\"theme\":".to_vec(),
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(SETTINGS_FILE), &damaged).unwrap();
        let (store, recovery) = open(home.path());
        let recovery = recovery.expect("the damage is reported");
        assert_eq!(recovery.reset_keys, None);
        assert_eq!(std::fs::read(&recovery.backup).unwrap(), damaged);
        assert!(recovery.message().contains("退避"));
        assert!(
            !home.path().join(SETTINGS_FILE).exists(),
            "nothing is written by reading"
        );
        store.update(&json!({"theme": "light"})).unwrap();
        assert_eq!(std::fs::read(&recovery.backup).unwrap(), damaged);
        assert_eq!(saved(home.path())["theme"], "light");
    }
}

#[test]
fn one_unusable_value_resets_only_its_key_and_keeps_the_original() {
    let home = tempfile::tempdir().unwrap();
    let original = json!({"theme": "purple", "workspaces": "x", "notifications": false, "defaultEffort": "high"});
    std::fs::write(home.path().join(SETTINGS_FILE), original.to_string()).unwrap();
    let (store, recovery) = open(home.path());
    let recovery = recovery.unwrap();
    let mut keys = recovery.reset_keys.clone().unwrap();
    keys.sort();
    assert_eq!(keys, ["theme", "workspaces"]);
    assert_eq!(
        std::fs::read_to_string(&recovery.backup).unwrap(),
        original.to_string()
    );
    assert!(!store.get().notifications);
    assert_eq!(store.get().default_effort, "high");
    assert_eq!(saved(home.path())["theme"], "dark");
}

#[test]
fn a_file_that_cannot_be_read_is_an_error_and_stays() {
    let home = tempfile::tempdir().unwrap();
    // A folder in the file's place cannot be read as a file.
    std::fs::create_dir(home.path().join(SETTINGS_FILE)).unwrap();
    let result = SettingsStore::open(home.path(), Settings::default());
    assert!(
        matches!(result, Err(SettingsError::Io { .. })),
        "{result:?}"
    );
    assert!(home.path().join(SETTINGS_FILE).is_dir());
    assert_eq!(files(home.path()), [SETTINGS_FILE]);
}

#[test]
fn a_byte_order_mark_is_accepted() {
    let home = tempfile::tempdir().unwrap();
    let mut bytes = b"\xef\xbb\xbf".to_vec();
    bytes.extend_from_slice(br#"{"theme":"system"}"#);
    std::fs::write(home.path().join(SETTINGS_FILE), bytes).unwrap();
    let (store, recovery) = open(home.path());
    assert_eq!(recovery, None);
    assert_eq!(store.get().theme, ad_config::settings::Theme::System);
}

#[test]
fn a_change_that_cannot_be_saved_does_not_take_effect() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    std::fs::create_dir(home.path().join(SETTINGS_FILE)).unwrap();
    let result = store.update(&json!({"theme": "light"}));
    assert!(
        matches!(result, Err(SettingsError::Io { .. })),
        "{result:?}"
    );
    assert_eq!(store.get().theme, ad_config::settings::Theme::Dark);
    assert_eq!(files(home.path()), [SETTINGS_FILE]);
}

#[test]
fn keys_that_named_the_agent_dsh_are_read_as_rpi() {
    let home = tempfile::tempdir().unwrap();
    let old = json!({
        "subagentRoutes": {
            "dsh": {"target": "cl", "model": "claude:opus", "effort": null},
            "cl": {"target": "dsh", "model": r#"["openai-codex","gpt-6-luna"]"#, "effort": "low"},
            "gp": {"target": "gp", "model": null, "effort": null},
        },
        "customInstructionItems": [{"id": "a", "title": "題", "body": "本文", "enabled": true,
            "targets": {"dsh": true, "claude": false}}],
        "taskPresets": {"reviewDsh": {"model": r#"["openai-codex","gpt-6-luna"]"#, "effort": "high"}},
        "agentTeams": {"leaderProvider": "local",
            "dshLeader": {"provider": "local", "model": "qwen3:8b", "effort": null}},
        "dshUpdateChannel": "next",
    });
    std::fs::write(home.path().join(SETTINGS_FILE), old.to_string()).unwrap();
    let (store, recovery) = open(home.path());
    assert_eq!(recovery, None);
    let settings = store.get();
    assert_eq!(settings.subagent_routes.rpi.target, "cl");
    assert_eq!(settings.subagent_routes.cl.target, "rpi");
    assert_eq!(settings.subagent_routes.cl.effort.as_deref(), Some("low"));
    assert_eq!(settings.custom_instructions(false, None), "本文");
    assert!(settings.task_presets.contains_key("reviewRpi"));
    assert!(!settings.task_presets.contains_key("reviewDsh"));
    let leader = settings.agent_teams.rpi_leader.as_ref().unwrap();
    assert_eq!(leader.model, "qwen3:8b");
    drop(settings);
    // The file written by the next change holds only the new names.
    store.update(&json!({"theme": "light"})).unwrap();
    let file = saved(home.path());
    assert!(file.get("dshUpdateChannel").is_none());
    assert!(file["subagentRoutes"].get("dsh").is_none());
    assert_eq!(file["subagentRoutes"]["rpi"]["target"], "cl");
    assert_eq!(file["subagentRoutes"]["cl"]["target"], "rpi");
    assert_eq!(
        file["customInstructionItems"][0]["targets"],
        json!({"rpi": true, "claude": false, "agy": false})
    );
    assert!(file["customInstructionItems"][0].get("models").is_none());
    assert!(file["taskPresets"].get("reviewDsh").is_none());
    assert!(file["agentTeams"].get("dshLeader").is_none());
    assert_eq!(file["agentTeams"]["rpiLeader"]["model"], "qwen3:8b");
}

#[test]
fn a_team_saved_before_rpi_keeps_its_leader() {
    use ad_config::settings::TeamSettings;
    // A running team's own settings (teams.json) are read here, not through the settings file.
    let saved = json!({
        "leaderProvider": "local",
        "dshLeader": {"provider": "local", "model": "qwen3:8b", "effort": null},
        "models": [{"provider": "local", "model": "qwen3:8b", "effort": null}],
    });
    let team = TeamSettings::from_saved(&saved);
    assert_eq!(team.rpi_leader.as_ref().unwrap().model, "qwen3:8b");
    // Its leader still matches its provider, so the team's settings can change.
    let changed = team.merged(&json!({"maxChildren": 2})).unwrap();
    assert_eq!(changed.rpi_leader, team.rpi_leader);
    let value = serde_json::to_value(&changed).unwrap();
    assert!(value.get("dshLeader").is_none());
    assert_eq!(value["rpiLeader"]["model"], "qwen3:8b");
    // With both names the new one is read.
    let both = json!({
        "leaderProvider": "local",
        "rpiLeader": {"provider": "local", "model": "new", "effort": null},
        "dshLeader": {"provider": "local", "model": "old", "effort": null},
    });
    assert_eq!(
        TeamSettings::from_saved(&both).rpi_leader.unwrap().model,
        "new"
    );
}

#[test]
fn a_custom_model_may_be_a_child_but_not_the_leader() {
    use ad_config::settings::TeamSettings;
    let team = TeamSettings::default()
        .merged(&json!({"models": [{"provider": "custom", "model": "pair-1", "effort": null}]}))
        .unwrap();
    assert_eq!(team.models[0].provider, "custom");
    let bad_id = TeamSettings::default()
        .merged(&json!({"models": [{"provider": "custom", "model": "Pair 1", "effort": null}]}))
        .unwrap_err();
    assert!(bad_id.contains("子のモデル"), "{bad_id}");
    let leader = TeamSettings::default()
        .merged(&json!({"leaderProvider": "custom"}))
        .unwrap_err();
    assert!(leader.contains("リーダー"), "{leader}");
    assert_eq!(
        TeamSettings::from_saved(&json!({"leaderProvider": "custom"})).leader_provider,
        "claude"
    );
}

#[test]
fn team_choices_of_a_retired_provider_stay_as_saved() {
    use ad_config::settings::TeamSettings;
    let saved = json!({
        "leaderProvider": "openscale",
        "rpiLeader": {"provider": "openscale", "model": "m", "effort": null},
        "models": [{"provider": "openscale", "model": "m", "effort": null}],
    });
    let team = TeamSettings::from_saved(&saved);
    assert_eq!(team.leader_provider, "openscale");
    assert!(team.check_children().unwrap_err().contains("OpenScale"));
    // Keeping it is allowed; picking it anew is not.
    let kept = team.merged(&json!({"models": saved["models"]})).unwrap();
    assert_eq!(kept.models.len(), 1);
    let fresh = TeamSettings::default()
        .merged(&json!({"models": saved["models"]}))
        .unwrap_err();
    assert!(fresh.contains("廃止"));
}

#[test]
fn earlier_team_choices_become_the_model_list() {
    use ad_config::settings::TeamSettings;
    let chosen = |team: &TeamSettings| -> Vec<(String, String, Option<String>)> {
        team.models
            .iter()
            .map(|m| (m.provider.clone(), m.model.clone(), m.effort.clone()))
            .collect()
    };
    let entry = |provider: &str, model: &str, effort: Option<&str>| {
        (
            provider.to_owned(),
            model.to_owned(),
            effort.map(str::to_owned),
        )
    };
    // A team that used "low" and "mid" keeps what it could start, and nothing else.
    let mut saved = json!({
        "modelMode": "tiers",
        "freeModels": [{"provider": "local", "model": "unused", "effort": null}],
        "gpt": {"enabled": true, "low": {"model": "gpt-6-luna"}, "mid": {"model": null}},
        "claude": {"enabled": true, "mid": {"enabled": false}},
        "codex": {"enabled": false, "low": {"model": "gpt-6-luna"}},
        "deepseek": {"enabled": true},
    });
    let team = TeamSettings::from_saved(&saved);
    assert_eq!(
        chosen(&team),
        [
            entry("gpt", "gpt-6-luna", Some("medium")),
            entry("claude", "haiku", None),
        ]
    );
    // Its GPT leader without a model of its own keeps the one it led with.
    assert_eq!(team.gpt_leader.model.as_deref(), Some("gpt-6-luna"));
    // The new form is read back as it is, and carries none of the earlier keys.
    let written = serde_json::to_value(&team).unwrap();
    assert_eq!(TeamSettings::from_saved(&written), team);
    for key in [
        "modelMode",
        "defaultModelMode",
        "freeModels",
        "gpt",
        "claude",
    ] {
        assert!(written.get(key).is_none(), "{key}");
    }
    // A team that used the list keeps the list.
    saved["modelMode"] = json!("free");
    assert_eq!(
        chosen(&TeamSettings::from_saved(&saved)),
        [entry("local", "unused", None)]
    );
}

#[test]
fn settings_keep_a_list_of_child_models_the_user_made() {
    let tiers =
        json!({"enabled": true, "low": {"model": "deepseek-flash"}, "mid": {"enabled": false}});
    for (list, expected) in [
        (
            json!([{"provider": "local", "model": "m", "effort": null}]),
            "m",
        ),
        (json!([]), "deepseek-flash"),
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(SETTINGS_FILE),
            serde_json::to_vec(&json!({"agentTeams": {
                "modelMode": "tiers", "freeModels": list, "deepseek": tiers,
            }}))
            .unwrap(),
        )
        .unwrap();
        let (store, _) = open(home.path());
        let models = &store.get().agent_teams.models;
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, expected);
    }
}

#[test]
fn listed_projects_get_colors_no_other_one_has() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let paths: Vec<String> = (1..24).map(|n| format!("C:/work/{n}")).collect();
    store
        .mutate(|settings| {
            settings.workspaces = paths.clone();
            Ok(())
        })
        .unwrap();
    // "My PC" and 23 projects take all 24 colors once.
    let mut used: Vec<i64> = store.get().project_colors.values().copied().collect();
    used.sort_unstable();
    assert_eq!(used, (0..24).collect::<Vec<_>>());

    // A hidden project holds no color, so the next one takes it.
    let freed = store.get().project_colors[&paths[0]];
    store
        .mutate(|settings| {
            settings.hidden_projects.push(paths[0].clone());
            settings.workspaces[0] = "C:/work/new".into();
            Ok(())
        })
        .unwrap();
    assert_eq!(store.get().project_colors["C:/work/new"], freed);
}

#[test]
fn team_presets_are_saved_by_name() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let preset = |model: &str, count: u32| {
        json!({"maxChildren": count,
            "models": [{"provider": "gpt", "model": model, "effort": null}]})
    };
    let save = |patch: serde_json::Value| store.update(&json!({"teamPresets": patch}));
    save(json!({"軽い作業": preset("gpt-6-luna", 8)})).unwrap();
    save(json!({"しっかり": preset("gpt-6.1-sol", 2)})).unwrap();
    // Saving a name again replaces it where it is.
    save(json!({"軽い作業": preset("gpt-6.1-terra", 4)})).unwrap();
    let names = |settings: &ad_config::settings::Settings| -> Vec<(String, u32, String)> {
        settings
            .team_presets
            .iter()
            .map(|p| (p.name.clone(), p.max_children, p.models[0].model.clone()))
            .collect()
    };
    let (reopened, _) = open(home.path());
    assert_eq!(
        names(&reopened.get()),
        [
            ("軽い作業".to_owned(), 4, "gpt-6.1-terra".to_owned()),
            ("しっかり".to_owned(), 2, "gpt-6.1-sol".to_owned()),
        ]
    );
    // The team's own settings are not a preset's to change.
    assert!(store.get().agent_teams.models.is_empty());
    for wrong in [
        json!({"": preset("gpt-6-luna", 1)}),
        json!({" 空白 ": preset("gpt-6-luna", 1)}),
        json!({"a\nb": preset("gpt-6-luna", 1)}),
        json!({"あ".repeat(41): preset("gpt-6-luna", 1)}),
        json!({"x": preset("gpt-6-luna", 25)}),
        json!({"x": {"maxChildren": 1, "models": []}}),
        json!({"x": {"models": preset("gpt-6-luna", 1)["models"]}}),
        json!({"x": {"maxChildren": 1,
            "models": [{"provider": "openscale", "model": "m", "effort": null}]}}),
    ] {
        assert!(save(wrong.clone()).is_err(), "{wrong}");
    }
    for index in 0..18 {
        save(json!({format!("{index}"): preset("gpt-6-luna", 1)})).unwrap();
    }
    assert!(save(json!({"21個目": preset("gpt-6-luna", 1)})).is_err());
    save(json!({"しっかり": null, "ない名前": null})).unwrap();
    save(json!({"21個目": preset("gpt-6-luna", 1)})).unwrap();
    assert_eq!(store.get().team_presets.len(), 20);
    assert!(
        store
            .get()
            .team_presets
            .iter()
            .all(|p| p.name != "しっかり")
    );
}

#[test]
fn prompt_presets_start_with_defaults_and_stay_as_saved() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let defaults = store.get().prompt_presets.clone();
    assert_eq!(defaults.len(), 6);
    let value = serde_json::to_value(&*store.get()).unwrap();
    assert_eq!(value["promptPresets"][0]["workspace"], Value::Null);
    assert_eq!(value["promptPresets"][0]["favorite"], false);
    for preset in &defaults {
        // The built-in file follows the rules a saved preset is held to.
        let patch = json!({"promptPresets": {preset.id.clone(): {
            "name": preset.name, "text": preset.text,
            "workspace": preset.workspace, "favorite": preset.favorite}}});
        store.update(&patch).unwrap();
        assert_eq!(store.get().prompt_presets, defaults);
    }
    // A saved settings file without the key still gets them.
    std::fs::write(home.path().join(SETTINGS_FILE), r#"{"theme":"light"}"#).unwrap();
    let (old, _) = open(home.path());
    assert_eq!(old.get().prompt_presets, defaults);
    // Deleting all of them is kept after a restart.
    let ids: serde_json::Map<String, Value> = defaults
        .iter()
        .map(|preset| (preset.id.clone(), Value::Null))
        .collect();
    old.update(&json!({"promptPresets": ids})).unwrap();
    assert!(old.get().prompt_presets.is_empty());
    assert_eq!(saved(home.path())["promptPresets"], json!([]));
    let (reopened, recovery) = open(home.path());
    assert_eq!(recovery, None);
    assert!(reopened.get().prompt_presets.is_empty());
}

#[test]
fn prompt_presets_are_merged_by_id() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let save = |patch: Value| store.update(&json!({"promptPresets": patch}));
    let text = "一行目\n\n  字下げ\n";
    save(json!({"mine_1": {"name": " 自分用 ", "text": text,
        "workspace": "C:/work/a", "favorite": true}}))
    .unwrap();
    let kept = store.get().prompt_presets.clone();
    let mine = kept.iter().find(|p| p.id == "mine_1").unwrap();
    assert_eq!(kept.len(), 7);
    assert_eq!(
        (
            &*mine.name,
            &*mine.text,
            mine.workspace.as_deref(),
            mine.favorite
        ),
        ("自分用", text, Some("C:/work/a"), true)
    );
    // Other presets are left alone; a saved id keeps its place; null makes it shared.
    save(json!({"mine_1": {"name": "改名", "text": "x", "workspace": null, "favorite": false}}))
        .unwrap();
    let now = store.get().prompt_presets.clone();
    assert_eq!(now.len(), 7);
    assert_eq!(now[..6], kept[..6]);
    assert_eq!(
        (
            &*now[6].name,
            &*now[6].text,
            &now[6].workspace,
            now[6].favorite
        ),
        ("改名", "x", &None, false)
    );
    // A field left out keeps its saved value.
    save(json!({"mine_1": {"favorite": true}})).unwrap();
    assert_eq!(store.get().prompt_presets[6].text, "x");
    assert!(store.get().prompt_presets[6].favorite);
    let (reopened, _) = open(home.path());
    assert_eq!(reopened.get().prompt_presets, store.get().prompt_presets);

    let before = store.get().prompt_presets.clone();
    let entry = |name: &str, text: &str| json!({"name": name, "text": text});
    for wrong in [
        json!({"": entry("a", "b")}),
        json!({"a b": entry("a", "b")}),
        json!({"あ": entry("a", "b")}),
        json!({"a".repeat(65): entry("a", "b")}),
        json!({"x": entry("", "b")}),
        json!({"x": entry("  ", "b")}),
        json!({"x": entry("a\nb", "b")}),
        json!({"x": entry(&"あ".repeat(61), "b")}),
        json!({"x": entry("a", "")}),
        json!({"x": entry("a", " \n ")}),
        json!({"x": entry("a", &"あ".repeat(20_001))}),
        json!({"x": {"name": "a"}}),
        json!({"x": {"text": "b"}}),
        json!({"x": {"name": "a", "text": "b", "workspace": ""}}),
        json!({"x": {"name": "a", "text": "b", "workspace": 3}}),
        json!({"x": {"name": "a", "text": "b", "favorite": "yes"}}),
        json!({"x": {"name": 1, "text": "b"}}),
        json!({"x": "text"}),
        json!({"ok": entry("a", "b"), "bad id": entry("a", "b")}),
        json!({"ok": entry("a", "b"), "x": entry("", "b")}),
    ] {
        assert!(save(wrong.clone()).is_err(), "{wrong}");
        assert_eq!(store.get().prompt_presets, before, "{wrong}");
    }
    assert!(store.update(&json!({"promptPresets": [1]})).is_err());
    // The limit: 100 in all, and a patch that removes as it adds stays inside it.
    let many: serde_json::Map<String, Value> = (0..93)
        .map(|n| (format!("p{n}"), entry("n", "t")))
        .collect();
    save(Value::Object(many)).unwrap();
    assert_eq!(store.get().prompt_presets.len(), 100);
    assert!(save(json!({"over": entry("n", "t")})).is_err());
    save(json!({"over": entry("n", "t"), "p0": null})).unwrap();
    assert_eq!(store.get().prompt_presets.len(), 100);
    assert!(save(json!({"over": entry("m", "u")})).is_ok());
    save(json!({"nothing": null})).unwrap();
    let saved = store.get();
    let over = saved
        .prompt_presets
        .iter()
        .find(|p| p.id == "over")
        .unwrap();
    assert_eq!(over.text, "u");
}
#[test]
fn starred_team_tags_are_saved_by_tag() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let save = |patch: serde_json::Value| store.update(&json!({"teamTags": patch}));
    save(json!({"レビュー": {"harness": " 直さず\n指摘だけ "}})).unwrap();
    save(json!({"Docs": {"harness": "x"}})).unwrap();
    save(json!({"実装": {}})).unwrap();
    // Tags compare without case: saving one again replaces it where it is, with the new spelling.
    save(json!({"docs": {"harness": null}})).unwrap();
    let tags = |settings: &ad_config::settings::Settings| -> Vec<(String, Option<String>)> {
        settings
            .team_tags
            .iter()
            .map(|t| (t.tag.clone(), t.harness.clone()))
            .collect()
    };
    let (reopened, _) = open(home.path());
    assert_eq!(
        tags(&reopened.get()),
        [
            ("レビュー".to_owned(), Some("直さず\n指摘だけ".to_owned())),
            ("docs".to_owned(), None),
            ("実装".to_owned(), None),
        ]
    );
    for wrong in [
        json!({"": {}}),
        json!({" 空白 ": {}}),
        json!({"a\nb": {}}),
        json!({"あ".repeat(13): {}}),
        json!({"x": "指示"}),
        json!({"x": {"harness": "あ".repeat(501)}}),
    ] {
        assert!(save(wrong.clone()).is_err(), "{wrong}");
    }
    for index in 0..27 {
        save(json!({format!("{index}"): {}})).unwrap();
    }
    assert!(save(json!({"31個目": {}})).is_err());
    save(json!({"DOCS": null, "ないタグ": null})).unwrap();
    save(json!({"31個目": {}})).unwrap();
    assert_eq!(store.get().team_tags.len(), 30);
    assert!(store.get().team_tags.iter().all(|t| t.tag != "docs"));
    // A rename takes the old tag's place, also when the list is full.
    save(json!({"指摘": {"harness": "短く", "from": "レビュー"}})).unwrap();
    let first = &store.get().team_tags[0];
    assert_eq!(
        (first.tag.as_str(), first.harness.as_deref()),
        ("指摘", Some("短く"))
    );
    assert_eq!(store.get().team_tags.len(), 30);
    // Not onto another saved tag.
    assert!(save(json!({"実装": {"from": "指摘"}})).is_err());
    assert!(save(json!({"y": {"from": 1}})).is_err());
}

#[test]
fn team_roles_are_checked_and_kept_in_settings_and_presets() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let roles = json!([
        {"provider": "claude", "model": "sonnet", "effort": null, "tag": " 実装 "},
        {"provider": "claude", "model": "sonnet", "effort": null, "tag": "レビュー",
            "harness": "直さず\n指摘だけ"},
        {"provider": "claude", "model": "haiku", "effort": null, "tag": "", "harness": "  "},
    ]);
    store
        .update(&json!({"agentTeams": {"models": roles}}))
        .unwrap();
    store
        .update(&json!({"teamPresets": {"役割": {"maxChildren": 3, "models": roles}}}))
        .unwrap();
    let (reopened, _) = open(home.path());
    let settings = reopened.get();
    for models in [
        &settings.agent_teams.models,
        &settings.team_presets[0].models,
    ] {
        let read: Vec<(Option<&str>, Option<&str>)> = models
            .iter()
            .map(|m| (m.tag.as_deref(), m.harness.as_deref()))
            .collect();
        assert_eq!(
            read,
            [
                (Some("実装"), None),
                (Some("レビュー"), Some("直さず\n指摘だけ")),
                (None, None),
            ]
        );
    }
    // A choice without a role is saved as before.
    let written = serde_json::to_value(&settings.agent_teams.models[2]).unwrap();
    assert_eq!(
        written,
        json!({"provider": "claude", "model": "haiku", "effort": null})
    );
    let model = |extra: serde_json::Value| {
        let mut entry = json!({"provider": "claude", "model": "haiku", "effort": null});
        entry
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        entry
    };
    for wrong in [
        json!([model(json!({"tag": "あ".repeat(13)}))]),
        json!([model(json!({"tag": "a\nb"}))]),
        json!([model(json!({"tag": 1}))]),
        json!([model(json!({"harness": "あ".repeat(501)}))]),
        json!([model(json!({"tag": "調査"})), model(json!({"tag": "調査"}))]),
        json!([
            model(json!({"tag": "Review"})),
            model(json!({"tag": "review"}))
        ]),
        json!([model(json!({})), model(json!({"harness": "別"}))]),
    ] {
        assert!(
            store
                .update(&json!({"agentTeams": {"models": wrong}}))
                .is_err(),
            "{wrong}"
        );
    }
}

#[test]
fn instructions_kept_to_models_reach_only_those_models() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let base = serde_json::to_value(&store.get().custom_instruction_items).unwrap();
    store
        .update(&json!({
            "customInstructionItemsBase": base,
            "customInstructionItems": [
                {"id": "all", "title": "全部", "body": "共通", "enabled": true,
                    "targets": {"rpi": true, "claude": true, "agy": true}},
                {"id": "ds", "title": "DS", "body": "DeepSeek 向け", "enabled": true,
                    "targets": {"rpi": true, "claude": false}, "models": [" DeepSeek ", "deepseek", ""]},
                {"id": "opus", "title": "Opus", "body": "Opus 向け", "enabled": true,
                    "targets": {"rpi": false, "claude": true}, "models": ["opus"]},
                {"id": "off", "title": "オフ", "body": "使わない", "enabled": false,
                    "targets": {"rpi": true, "claude": true}, "models": ["deepseek"]}],
        }))
        .unwrap();
    let settings = store.get();
    assert_eq!(settings.custom_instruction_items[1].models, ["DeepSeek"]);
    assert_eq!(
        settings.custom_instructions(false, Some("deepseek-v4-pro")),
        "共通\n\nDeepSeek 向け"
    );
    assert_eq!(
        settings.custom_instructions(false, Some("gpt-6-luna")),
        "共通"
    );
    // Claude Code's alias and its full name, with the app's prefix or without.
    assert_eq!(
        settings.custom_instructions(true, Some("opus")),
        "共通\n\nOpus 向け"
    );
    assert_eq!(
        settings.custom_instructions(true, Some("claude:claude-opus-5-5")),
        "共通\n\nOpus 向け"
    );
    // The prefix is not part of the name.
    assert!(!ad_config::settings::instruction_fits_model(
        &["claude".into()],
        Some("claude:opus")
    ));
    // Claude Code's own default is a model the app does not know.
    assert_eq!(settings.custom_instructions(true, None), "共通");
    assert_eq!(settings.agy_instructions(Some("gemini-4-neon")), "共通");
}

#[test]
fn instruction_models_are_checked() {
    let home = tempfile::tempdir().unwrap();
    let (store, _) = open(home.path());
    let base = serde_json::to_value(&store.get().custom_instruction_items).unwrap();
    let with = |models: serde_json::Value| {
        json!({
            "customInstructionItemsBase": base,
            "customInstructionItems": [{"id": "a", "title": "題", "body": "本文", "enabled": true,
                "targets": {"rpi": true, "claude": true}, "models": models}],
        })
    };
    let many: Vec<String> = (0..11).map(|n| format!("model-{n}")).collect();
    for (models, error) in [
        (json!(many), "10個まで"),
        (json!(["x".repeat(65)]), "64文字まで"),
        (json!(["deepseek, gpt-5"]), "カンマ"),
        (json!("deepseek"), "文字列の配列"),
    ] {
        let message = store.update(&with(models)).unwrap_err().to_string();
        assert!(message.contains(error), "{message}");
    }
    assert!(store.get().custom_instruction_items.is_empty());
}
