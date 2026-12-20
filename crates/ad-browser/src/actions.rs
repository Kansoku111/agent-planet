use super::*;
use crate::page::Tab;
use ad_core::ContentBlock;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::collections::HashMap;
use std::fmt::Write;
use tokio::time::sleep;

impl Tab<'_> {
    pub async fn action(&mut self, name: &str, a: &Value, files: &Files<'_>) -> Result<ToolOutput> {
        match name {
            "take_snapshot" => return files.export(a, self.snapshot(flag(a, "verbose")).await?),
            "take_screenshot" => return self.capture(a, files).await,
            "evaluate_script" => return self.evaluate(a, files).await,
            "wait_for" => {
                ensure!(
                    a["text"].as_array().is_some_and(|v| !v.is_empty()),
                    "Specify at least one text"
                );
                let expression = format!(
                    "({}).some(t => document.body?.innerText.includes(t))",
                    a["text"]
                );
                loop {
                    if self.eval(&expression).await? == true {
                        break;
                    }
                    sleep(Duration::from_millis(50)).await;
                }
                return Ok(text(self.snapshot(false).await?));
            }
            "resize_page" => {
                self.cmd(
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width":a["width"],"height":a["height"],"deviceScaleFactor":1,"mobile":false
                    }),
                )
                .await?;
                self.page.emulation["viewport"] =
                    json!(format!("{}x{}x1", a["width"], a["height"]));
            }
            "hover" | "click" | "drag" | "press_key" | "fill_form" | "fill" | "upload_file"
            | "type_text" => self.input(name, a, files).await?,
            "lighthouse_audit"
            | "performance_start_trace"
            | "performance_stop_trace"
            | "performance_analyze_insight" => return self.diagnose(name, a, files).await,
            _ => return self.inspect(name, a, files).await,
        }
        if let Some(dialog) = self.events(|e| e.dialog.clone())? {
            return Ok(text(format!(
                "Dialog: {}. Use handle_dialog.",
                dialog["message"]
            )));
        }
        if flag(a, "includeSnapshot") {
            return Ok(text(self.snapshot(false).await?));
        }
        Ok(text(format!("{name} succeeded")))
    }
    pub fn node(&self, uid: &str) -> Result<i64> {
        ensure!(
            self.page.epoch == self.events(|e| e.epoch)?,
            "Page changed. Take a new snapshot."
        );
        self.page.nodes.get(uid).copied().with_context(|| {
            format!(
                "Element uid {uid:?} not found on page {}. Take a new snapshot.",
                self.page.id
            )
        })
    }
    pub async fn object(&self, uid: &str) -> Result<Value> {
        let response = self
            .cmd(
                "DOM.resolveNode",
                json!({"backendNodeId":self.node(uid)?,"objectGroup":"ap-elements"}),
            )
            .await?;
        let id = string(&response["object"], "objectId")?;
        Ok(json!(id))
    }
    async fn snapshot(&mut self, verbose: bool) -> Result<String> {
        let epoch = self.events(|e| e.epoch)?;
        let (main, frames, _) = tokio::try_join!(
            self.cmd("Accessibility.getFullAXTree", json!({})),
            self.cmd("Page.getFrameTree", json!({})),
            self.cmd(
                "Runtime.releaseObjectGroup",
                json!({"objectGroup":"ap-elements"})
            )
        )?;
        self.page.generation += 1;
        self.page.nodes.clear();
        let mut out = "## Latest page snapshot\n".to_owned();
        let mut index = 0;
        self.format_tree(&main, verbose, &mut out, &mut index)?;
        let mut stack = vec![&frames["frameTree"]];
        while let Some(frame) = stack.pop() {
            for f in frame["childFrames"].as_array().into_iter().flatten() {
                stack.push(f);
                if let Ok(tree) = self
                    .cmd(
                        "Accessibility.getFullAXTree",
                        json!({"frameId":f["frame"]["id"]}),
                    )
                    .await
                {
                    out.push_str("## Frame\n");
                    self.format_tree(&tree, verbose, &mut out, &mut index)?;
                }
            }
        }
        ensure!(
            epoch == self.events(|e| e.epoch)?,
            "Page changed while reading. Take a new snapshot."
        );
        self.page.epoch = epoch;
        Ok(out)
    }
    fn format_tree(
        &mut self,
        tree: &Value,
        verbose: bool,
        out: &mut String,
        index: &mut usize,
    ) -> Result<()> {
        let nodes = tree["nodes"].as_array().context("Missing AX nodes")?;
        let map: HashMap<_, _> = nodes
            .iter()
            .filter_map(|n| Some((n["nodeId"].as_str()?, n)))
            .collect();
        let mut stack = vec![(nodes.first().context("Empty AX tree")?, 0usize)];
        while let Some((n, depth)) = stack.pop() {
            let role = n["role"]["value"].as_str().unwrap_or_default();
            let name = n["name"]["value"].as_str().unwrap_or_default();
            let show = verbose
                || !(n["ignored"] == true
                    || matches!(role, "none" | "InlineTextBox")
                    || role == "generic" && name.is_empty());
            let mut level = depth;
            if show {
                out.push_str(&"  ".repeat(depth.min(40)));
                if let Some(id) = n["backendDOMNodeId"].as_i64() {
                    let uid = format!("{}_{}_{}", self.page.id, self.page.generation, index);
                    *index += 1;
                    write!(out, "uid={uid} ")?;
                    self.page.nodes.insert(uid, id);
                }
                out.push_str(role);
                if !name.is_empty() {
                    write!(out, " {name:?}")?
                }
                if let Some(value) = n["value"].get("value") {
                    write!(out, " value={value}")?
                }
                for p in n["properties"].as_array().into_iter().flatten() {
                    let key = p["name"].as_str().unwrap_or_default();
                    let val = &p["value"]["value"];
                    if !val.is_null()
                        && (verbose
                            || matches!(
                                key,
                                "url"
                                    | "checked"
                                    | "expanded"
                                    | "selected"
                                    | "disabled"
                                    | "required"
                                    | "focused"
                                    | "level"
                                    | "pressed"
                                    | "readonly"
                                    | "hasPopup"
                            ))
                    {
                        write!(out, " {key}={val}")?;
                    }
                }
                out.push('\n');
                level += 1;
            }
            for child in n["childIds"].as_array().into_iter().flatten().rev() {
                if let Some(next) = child.as_str().and_then(|id| map.get(id)) {
                    stack.push((next, level))
                }
            }
        }
        Ok(())
    }
    async fn capture(&self, a: &Value, files: &Files<'_>) -> Result<ToolOutput> {
        let fmt = a["format"].as_str().unwrap_or("jpeg");
        let mut params =
            json!({"format":fmt,"captureBeyondViewport":false,"optimizeForSpeed":true});
        if fmt != "png" && a["quality"].is_number() {
            params["quality"] = a["quality"].clone()
        }
        let full = flag(a, "fullPage");
        let (metrics, dpr) = tokio::try_join!(
            self.cmd("Page.getLayoutMetrics", json!({})),
            self.eval("window.devicePixelRatio")
        )?;
        let (x, y, w, h) = if let Some(uid) = a["uid"].as_str() {
            ensure!(!full, "Cannot use uid and fullPage together");
            let bounds = self.rect(uid).await?;
            (
                bounds[0]
                    + metrics["cssLayoutViewport"]["pageX"]
                        .as_f64()
                        .unwrap_or_default(),
                bounds[1]
                    + metrics["cssLayoutViewport"]["pageY"]
                        .as_f64()
                        .unwrap_or_default(),
                bounds[2],
                bounds[3],
            )
        } else if full {
            let size = &metrics["cssContentSize"];
            (
                0.,
                0.,
                size["width"].as_f64().unwrap_or_default(),
                size["height"].as_f64().unwrap_or_default(),
            )
        } else {
            let v = &metrics["cssVisualViewport"];
            (
                v["pageX"].as_f64().unwrap_or_default(),
                v["pageY"].as_f64().unwrap_or_default(),
                v["clientWidth"].as_f64().unwrap_or_default(),
                v["clientHeight"].as_f64().unwrap_or_default(),
            )
        };
        ensure!(
            w > 0. && h > 0. && w * h <= 128_000_000.,
            "Invalid screenshot area"
        );
        let scale = if a["filePath"].is_string() {
            1.
        } else {
            (1440. / (w * dpr.as_f64().unwrap_or(1.))).min(1.)
        };
        if full || a["uid"].is_string() || scale < 1. {
            params["captureBeyondViewport"] = json!(true);
            params["clip"] = json!({"x":x,"y":y,"width":w,"height":h,"scale":scale});
        }
        let mut result = self.cmd("Page.captureScreenshot", params).await?;
        let Value::String(data) = result["data"].take() else {
            bail!("Missing screenshot")
        };
        if let Some(file) = a["filePath"].as_str() {
            return files.save(file, &STANDARD.decode(data)?);
        }
        Ok(ToolOutput {
            content: vec![ContentBlock::Image {
                media_type: format!("image/{fmt}"),
                data,
            }],
            ..Default::default()
        })
    }
    pub async fn eval(&self, expression: &str) -> Result<Value> {
        let opts = json!({"expression":expression,"returnByValue":true,"awaitPromise":true,"userGesture":true});
        value(self.cmd("Runtime.evaluate", opts).await?)
    }
    async fn evaluate(&self, a: &Value, files: &Files<'_>) -> Result<ToolOutput> {
        let code = string(a, "function")?;
        let mut args = Vec::new();
        for uid in a["args"].as_array().into_iter().flatten() {
            args.push(json!({"objectId":self.object(uid.as_str().context("Invalid uid")?).await?}))
        }
        let mut changes = self.wire.changes.clone();
        let run = async {
            if let Some(first) = args.first() {
                let opts = json!({
                    "objectId":first["objectId"],"arguments":args,"functionDeclaration":code,
                    "returnByValue":true,"awaitPromise":true,"userGesture":true
                });
                value(self.cmd("Runtime.callFunctionOn", opts).await?)
            } else {
                self.eval(&format!("({code}\n)()")).await
            }
        };
        tokio::pin!(run);
        let output = loop {
            tokio::select! {
                r=&mut run=>break r?,
                r=changes.changed()=>{r?;if self.events(|e|e.dialog.is_some())?{self.cmd("Page.handleJavaScriptDialog",json!({"accept":a["dialogAction"]!="dismiss"})).await?;}}
            }
        };
        if a["waitForStableDom"] != false {
            self.eval("new Promise(resolve=>{let t;const end=()=>{o.disconnect();clearTimeout(t);resolve(true)};const changed=()=>{clearTimeout(t);t=setTimeout(end,40)};const o=new MutationObserver(changed);o.observe(document,{subtree:true,childList:true,attributes:true,characterData:true});changed();setTimeout(end,500)})").await?;
        }
        files.export(a, output.to_string())
    }
}
pub fn value(mut response: Value) -> Result<Value> {
    if let Some(err) = response.get("exceptionDetails") {
        bail!(
            "{}",
            err["exception"]["description"]
                .as_str()
                .or(err["text"].as_str())
                .unwrap_or("Script failed")
        )
    }
    Ok(response["result"]["value"].take())
}
