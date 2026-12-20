use super::*;
use crate::events::Events;
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
pub struct Pages {
    tabs: BTreeMap<u64, Page>,
    selected: u64,
    next: u64,
    contexts: HashMap<String, String>,
    browser: String,
}
#[derive(Default)]
pub struct Page {
    pub id: u64,
    pub target: String,
    pub sid: String,
    pub nodes: HashMap<String, i64>,
    pub epoch: u64,
    pub generation: u64,
    pub recording: bool,
    keep_open: bool,
    pub trace: Option<tempfile::NamedTempFile>,
    pub reports: Option<tempfile::TempDir>,
    pub emulation: Value,
}
pub struct Tab<'a> {
    pub wire: &'a Wire,
    pub page: &'a mut Page,
}
impl Tab<'_> {
    pub async fn cmd(&self, name: &str, params: Value) -> Result<Value> {
        self.wire.send(&self.page.sid, name, params).await
    }
    pub fn events<T>(&self, f: impl FnOnce(&mut Events) -> T) -> Result<T> {
        self.wire.events(&self.page.sid, f)
    }
    async fn attach(&mut self) -> Result<()> {
        let attached = self
            .wire
            .root(
                "Target.attachToTarget",
                json!({"targetId":self.page.target,"flatten":true}),
            )
            .await?;
        self.page.sid = string(&attached, "sessionId")?.into();
        self.wire.register(&self.page.sid);
        self.page.nodes.clear();
        self.page.recording = false;
        tokio::try_join!(
            self.cmd("Page.enable", json!({})),
            self.cmd("Runtime.enable", json!({})),
            self.cmd(
                "Emulation.setFocusEmulationEnabled",
                json!({"enabled":true})
            ),
            self.cmd("Log.enable", json!({})),
            self.cmd(
                "Network.enable",
                json!({"maxTotalBufferSize":4194304,"maxResourceBufferSize":1048576})
            ),
            self.cmd("Page.setLifecycleEventsEnabled", json!({"enabled":true}))
        )?;
        Ok(())
    }
    async fn dialog(&self, accept: bool, prompt: &Value) -> Result<()> {
        let mut args = json!({"accept":accept});
        if prompt.is_string() {
            args["promptText"] = prompt.clone()
        }
        self.cmd("Page.handleJavaScriptDialog", args).await?;
        Ok(())
    }
    pub async fn navigate(&mut self, a: &Value) -> Result<()> {
        let script = if let Some(value) = a["initScript"].as_str() {
            Some(
                self.cmd(
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({"source":value}),
                )
                .await?,
            )
        } else {
            None
        };
        let result = self.move_page(a).await;
        if let Some(s) = script {
            self.cmd(
                "Page.removeScriptToEvaluateOnNewDocument",
                json!({"identifier":s["identifier"]}),
            )
            .await?;
        }
        result
    }
    async fn move_page(&self, a: &Value) -> Result<()> {
        let action = a["type"].as_str().unwrap_or("url");
        let (name, args) = match action {
            "reload" => ("Page.reload", json!({"ignoreCache":flag(a,"ignoreCache")})),
            "back" | "forward" => {
                let hist = self.cmd("Page.getNavigationHistory", json!({})).await?;
                let index = hist["currentIndex"].as_i64().unwrap_or(0)
                    + if action == "back" { -1 } else { 1 };
                let id = &hist["entries"][index as usize]["id"];
                ensure!(!id.is_null(), "No history entry");
                ("Page.navigateToHistoryEntry", json!({"entryId":id}))
            }
            _ => {
                let url = string(a, "url")?;
                ensure!(
                    url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("data:")
                        || url.starts_with("file:")
                        || url == "about:blank",
                    "Unsupported URL"
                );
                ("Page.navigate", json!({"url":url}))
            }
        };
        let mut changes = self.wire.changes.clone();
        let (epoch, same) = self.events(|e| (e.epoch, e.same_document))?;
        // A beforeunload prompt can precede the acknowledgement or follow it (reload).
        let dismiss = a["handleBeforeUnload"] == "dismiss";
        let handle_prompt = async || -> Result<bool> {
            if self.events(|e| {
                e.dialog
                    .as_ref()
                    .is_some_and(|d| d["type"] == "beforeunload")
            })? {
                self.dialog(!dismiss, &Value::Null).await?;
                return Ok(dismiss);
            }
            Ok(false)
        };
        let nav = self.cmd(name, args);
        tokio::pin!(nav);
        let response = loop {
            tokio::select! {
                r = &mut nav => break r?,
                r = changes.changed() => {
                    r?;
                    if handle_prompt().await? { return Ok(()) }
                }
            }
        };
        if let Some(error) = response["errorText"].as_str() {
            bail!("Navigation failed: {error}")
        }
        if action == "url" && response["loaderId"].is_null() {
            return Ok(());
        }
        loop {
            if handle_prompt().await? {
                return Ok(());
            }
            if self.events(|e| {
                e.dialog.is_some()
                    || e.same_document != same
                    || (e.epoch > epoch && !e.loaded.is_empty())
            })? {
                return Ok(());
            }
            changes.changed().await?;
        }
    }
}
impl Pages {
    pub async fn reconnect(&mut self, wire: &Wire) -> Result<()> {
        if self.browser != wire.url {
            self.contexts.clear();
            self.tabs.clear();
            self.browser = wire.url.clone();
            if let Some(id) = &wire.startup {
                self.selected = self.add(wire, id).await?;
            }
        } else {
            self.contexts.clear();
            self.refresh(wire).await?;
            for page in self.tabs.values_mut() {
                Tab { wire, page }.attach().await?;
            }
        }
        if self.tabs.is_empty() {
            self.open(wire, &json!({})).await?;
        }
        Ok(())
    }
    async fn open(&mut self, wire: &Wire, a: &Value) -> Result<u64> {
        let background = flag(a, "background");
        let mut params = json!({"url":"about:blank","background":background});
        if let Some(name) = a["isolatedContext"].as_str() {
            if !self.contexts.contains_key(name) {
                let result = wire
                    .root(
                        "Target.createBrowserContext",
                        json!({"disposeOnDetach":true}),
                    )
                    .await?;
                self.contexts
                    .insert(name.into(), string(&result, "browserContextId")?.into());
            }
            params["browserContextId"] = json!(self.contexts[name]);
        }
        let result = wire.root("Target.createTarget", params).await?;
        let id = self.add(wire, string(&result, "targetId")?).await?;
        if flag(a, "keepOpen")
            && a["isolatedContext"].is_null()
            && let Some(page) = self.tabs.get_mut(&id)
        {
            page.keep_open = true;
        }
        if !background {
            self.selected = id
        }
        Ok(id)
    }
    async fn add(&mut self, wire: &Wire, target: &str) -> Result<u64> {
        self.next += 1;
        let id = self.next;
        let page = self.tabs.entry(id).or_insert_with(|| Page {
            id,
            generation: uuid::Uuid::new_v4().as_u128() as u64,
            target: target.into(),
            ..Default::default()
        });
        Tab { wire, page }.attach().await?;
        Ok(id)
    }
    async fn refresh(&mut self, wire: &Wire) -> Result<String> {
        let result = wire
            .root("Target.getTargets", json!({"filter":[{"type":"page"}]}))
            .await?;
        let targets = result["targetInfos"]
            .as_array()
            .context("Missing targets")?;
        for info in targets {
            let id = string(info, "targetId")?;
            if info["type"] == "page"
                && !self.tabs.values().any(|p| p.target == id)
                && self.tabs.values().any(|p| p.target == info["openerId"])
            {
                self.add(wire, id).await?;
            }
        }
        self.tabs
            .retain(|_, p| targets.iter().any(|v| v["targetId"] == p.target));
        if !self.tabs.contains_key(&self.selected) {
            self.selected = self.tabs.keys().next_back().copied().unwrap_or_default()
        }
        let mut out = "## Pages".to_string();
        for (&id, page) in &self.tabs {
            if let Some(v) = targets.iter().find(|v| v["targetId"] == page.target) {
                out.push_str(&format!(
                    "\n{id}: {} ({}){}",
                    v["title"].as_str().unwrap_or_default(),
                    v["url"].as_str().unwrap_or_default(),
                    if self.selected == id {
                        " [selected]"
                    } else {
                        ""
                    }
                ));
            }
        }
        Ok(out)
    }
    pub async fn close(&mut self, wire: &Wire) {
        let _ = self.refresh(wire).await;
        for p in self.tabs.values().filter(|p| !p.keep_open) {
            let _ = wire
                .root("Target.closeTarget", json!({"targetId":p.target}))
                .await;
        }
        self.tabs.clear();
    }
    pub async fn run(
        &mut self,
        wire: &Wire,
        name: &str,
        a: &Value,
        files: &Files<'_>,
    ) -> Result<ToolOutput> {
        if name == "list_pages" {
            return Ok(text(self.refresh(wire).await?));
        }
        if matches!(name, "new_page" | "navigate_page")
            && let Some(url) = a["url"].as_str().filter(|s| s.starts_with("file:"))
        {
            let local = url::Url::parse(url)?
                .to_file_path()
                .map_err(|_| anyhow::anyhow!("Invalid file URL"))?;
            files.path(local.to_str().context("Invalid filename")?, false)?;
        }
        let id = if name == "new_page" {
            self.open(wire, a).await?
        } else {
            a["pageId"].as_u64().context("Invalid pageId")?
        };
        let count = self.tabs.len();
        let page = self
            .tabs
            .get_mut(&id)
            .with_context(|| format!("Page {id} not found. Use list_pages."))?;
        let mut tab = Tab { wire, page };
        if name == "handle_dialog" {
            tab.dialog(a["action"] == "accept", &a["promptText"])
                .await?;
            return Ok(text("Dialog handled"));
        }
        if name != "close_page"
            && let Some(dialog) = tab.events(|e| e.dialog.clone())?
        {
            bail!("Use handle_dialog first: {}", dialog["message"])
        }
        match name {
            "new_page" | "navigate_page" => tab.navigate(a).await?,
            "close_page" => {
                ensure!(
                    count > 1,
                    "The last open page cannot be closed. It is fine to keep it open."
                );
                wire.root("Target.closeTarget", json!({"targetId":tab.page.target}))
                    .await?;
                wire.forget(&tab.page.sid);
                self.tabs.remove(&id);
            }
            "select_page" => {
                if let Some(keep) = a["keepOpen"].as_bool() {
                    tab.page.keep_open = keep;
                }
                if flag(a, "bringToFront") {
                    tab.cmd("Page.bringToFront", json!({})).await?;
                }
                self.selected = id;
            }
            _ => return tab.action(name, a, files).await,
        }
        Ok(text(self.refresh(wire).await?))
    }
}
