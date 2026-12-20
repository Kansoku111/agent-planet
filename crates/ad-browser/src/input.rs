use super::*;
use crate::actions::value;
use crate::page::Tab;

impl Tab<'_> {
    pub async fn rect(&self, uid: &str) -> Result<[f64; 4]> {
        let node = json!({"backendNodeId":self.node(uid)?});
        self.cmd("DOM.scrollIntoViewIfNeeded", node.clone()).await?;
        let model = self.cmd("DOM.getBoxModel", node).await?;
        let q = model["model"]["border"]
            .as_array()
            .context("No element box")?;
        ensure!(q.len() == 8, "Invalid box");
        let xy = |i: usize| q[i].as_f64().unwrap_or_default();
        Ok([xy(0), xy(1), xy(4) - xy(0), xy(5) - xy(1)])
    }
    async fn on(&self, uid: &str, js: &str, args: Value) -> Result<Value> {
        let options = json!({"objectId":self.object(uid).await?,"functionDeclaration":js,"arguments":args,"returnByValue":true,"userGesture":true});
        value(self.cmd("Runtime.callFunctionOn", options).await?)
    }
    async fn point(&self, uid: &str) -> Result<(f64, f64)> {
        // Retry only before dispatch, never once a press may have reached the page.
        let ready = r#"function(){
            const e=this.nodeType===3?this.parentElement:this;
            if(!e?.isConnected||e.matches(':disabled,[aria-disabled=true]'))return false;
            const r=e.getBoundingClientRect();
            const hit=e.getRootNode().elementFromPoint(r.x+r.width/2,r.y+r.height/2);
            return hit===e||e.contains(hit);
        }"#;
        let mut interval = tokio::time::interval(Duration::from_millis(50));
        for _ in 0..40 {
            let [x, y, w, h] = self.rect(uid).await?;
            if w > 0. && h > 0. && self.on(uid, ready, json!([])).await? == true {
                return Ok((x + w / 2., y + h / 2.));
            }
            interval.tick().await;
        }
        bail!("Element is disabled, covered or outside the viewport")
    }
    async fn dispatch(&self, method: &str, params: Value) -> Result<()> {
        let mut changes = self.wire.changes.clone();
        let request = self.cmd(method, params);
        tokio::pin!(request);
        loop {
            tokio::select! {
                result=&mut request=>{result?;return Ok(())},
                result=changes.changed()=>{result?;if self.events(|e|e.dialog.is_some())?{return Ok(())}}
            }
        }
    }
    async fn mouse(&self, kind: &str, (x, y): (f64, f64), pressed: bool, count: i32) -> Result<()> {
        let args = json!({"type":kind,"x":x,"y":y,"button":if count>0||pressed{"left"}else{"none"},
            "buttons":if pressed{1}else{0},"clickCount":count});
        self.dispatch("Input.dispatchMouseEvent", args).await
    }
    async fn file_input(&self, uid: &str) -> Result<i64> {
        let node = self.node(uid)?;
        if self
            .on(
                uid,
                "function(){return this.matches('input[type=file]')}",
                json!([]),
            )
            .await?
            == true
        {
            return Ok(node);
        }
        let xy = self.point(uid).await?;
        self.events(|e| e.chooser = None)?;
        let mut changes = self.wire.changes.clone();
        self.cmd(
            "Page.setInterceptFileChooserDialog",
            json!({"enabled":true}),
        )
        .await?;
        let wait = async {
            self.mouse("mouseMoved", xy, false, 0).await?;
            self.mouse("mousePressed", xy, true, 1).await?;
            self.mouse("mouseReleased", xy, false, 1).await?;
            loop {
                if let Some(id) = self.events(|e| e.chooser.take())? {
                    return Ok(id);
                }
                changes.changed().await?;
            }
        };
        let result = timeout(Duration::from_secs(5), wait).await;
        self.cmd(
            "Page.setInterceptFileChooserDialog",
            json!({"enabled":false}),
        )
        .await?;
        result.context("No file chooser opened")?
    }
    async fn fill(&self, a: &Value) -> Result<()> {
        let uid = string(a, "uid")?;
        let result = self
            .on(uid, include_str!("fill.js"), json!([{"value":a["value"]}]))
            .await?;
        if result == "insert" {
            self.cmd("Input.insertText", json!({"text":a["value"]}))
                .await?;
        }
        Ok(())
    }
    async fn key(&self, combo: &str) -> Result<()> {
        let mut parts = combo.split('+').collect::<Vec<_>>();
        let key = parts.pop().context("Missing key")?;
        let mut modifiers = 0;
        for part in parts {
            modifiers |= match part {
                "Alt" => 1,
                "Control" | "Ctrl" => 2,
                "Meta" => 4,
                "Shift" => 8,
                _ => bail!("Unknown modifier {part}"),
            };
        }
        let (vk, code, chars) = match key {
            "Enter" => (13, key.into(), "\r"),
            "Tab" => (9, key.into(), ""),
            "Backspace" => (8, key.into(), ""),
            "Escape" => (27, key.into(), ""),
            "Space" | " " => (32, "Space".into(), " "),
            "PageUp" => (33, key.into(), ""),
            "PageDown" => (34, key.into(), ""),
            "End" => (35, key.into(), ""),
            "Home" => (36, key.into(), ""),
            "ArrowLeft" => (37, key.into(), ""),
            "ArrowUp" => (38, key.into(), ""),
            "ArrowRight" => (39, key.into(), ""),
            "ArrowDown" => (40, key.into(), ""),
            "Insert" => (45, key.into(), ""),
            "Delete" => (46, key.into(), ""),
            s if s.len() == 1 => {
                let c = s.as_bytes()[0].to_ascii_uppercase();
                (
                    c,
                    if c.is_ascii_digit() {
                        format!("Digit{s}")
                    } else {
                        format!("Key{}", char::from(c))
                    },
                    s,
                )
            }
            s if s.starts_with('F') => {
                let n = s[1..].parse::<u8>()?;
                ensure!((1..=24).contains(&n), "Invalid function key");
                (111 + n, key.to_string(), "")
            }
            _ => bail!("Unsupported key {key}"),
        };
        for down in [true, false] {
            let text = if down && modifiers & 7 == 0 {
                chars
            } else {
                ""
            };
            let args = json!({"key":if key=="Space"{" "}else{key},"code":code,"windowsVirtualKeyCode":vk,
                "modifiers":modifiers,"text":text,"type":if !down{"keyUp"}else if text.is_empty(){"rawKeyDown"}else{"keyDown"}});
            self.dispatch("Input.dispatchKeyEvent", args).await?;
            if self.events(|e| e.dialog.is_some())? {
                break;
            }
        }
        Ok(())
    }
    pub async fn input(&self, name: &str, a: &Value, files: &Files<'_>) -> Result<()> {
        match name {
            "fill" => self.fill(a).await?,
            "fill_form" => {
                let fields = a["elements"].as_array().context("Missing fields")?;
                for field in fields {
                    self.node(string(field, "uid")?)?;
                }
                for field in fields {
                    self.fill(field).await?;
                }
            }
            "upload_file" => {
                let paths = files.upload(a)?;
                let node = self.file_input(string(a, "uid")?).await?;
                self.cmd(
                    "DOM.setFileInputFiles",
                    json!({"files":paths,"backendNodeId":node}),
                )
                .await?;
            }
            "type_text" => {
                self.cmd("Input.insertText", json!({"text":a["text"]}))
                    .await?;
                if let Some(key) = a["submitKey"].as_str() {
                    self.key(key).await?
                }
            }
            "press_key" => self.key(string(a, "key")?).await?,
            "drag" => {
                let start = self.point(string(a, "from_uid")?).await?;
                let end = self.point(string(a, "to_uid")?).await?;
                self.mouse("mouseMoved", start, false, 0).await?;
                self.mouse("mousePressed", start, true, 1).await?;
                for i in 1..=10 {
                    let t = i as f64 / 10.;
                    self.mouse(
                        "mouseMoved",
                        (
                            start.0 + (end.0 - start.0) * t,
                            start.1 + (end.1 - start.1) * t,
                        ),
                        true,
                        0,
                    )
                    .await?;
                }
                self.mouse("mouseReleased", end, false, 1).await?;
            }
            _ => {
                let xy = self.point(string(a, "uid")?).await?;
                self.mouse("mouseMoved", xy, false, 0).await?;
                if name == "click" {
                    for count in 1..=if flag(a, "dblClick") { 2 } else { 1 } {
                        self.mouse("mousePressed", xy, true, count).await?;
                        self.mouse("mouseReleased", xy, false, count).await?;
                    }
                }
            }
        }
        Ok(())
    }
}
