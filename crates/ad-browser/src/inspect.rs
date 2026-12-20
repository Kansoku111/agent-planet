use super::*;
use crate::{events::History, page::Tab};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::fmt::Write;

fn range(a: &Value, default: usize) -> (usize, usize) {
    let size = a["pageSize"].as_u64().map_or(default, |n| n as usize);
    (
        size.saturating_mul(a["pageIdx"].as_u64().unwrap_or(0) as usize),
        size,
    )
}
fn list(history: &History, epoch: u64, net: bool, a: &Value) -> String {
    let (start, size) = range(a, usize::MAX);
    let (filter, keep, title) = if net {
        (
            "resourceTypes",
            "includePreservedRequests",
            "Network requests",
        )
    } else {
        ("types", "includePreservedMessages", "Console messages")
    };
    let mut out = format!("## {title}\n");
    for (id, _, v, _) in history
        .entries
        .iter()
        .filter(|(_, n, v, _)| {
            let kind = v["type"].as_str().unwrap_or_default().to_ascii_lowercase();
            let selected = a[filter].as_array().is_none_or(|f| {
                f.is_empty()
                    || f.iter()
                        .any(|t| t.as_str().is_some_and(|t| t.eq_ignore_ascii_case(&kind)))
            });
            let recent = epoch.saturating_sub(*n) <= if flag(a, keep) { 3 } else { 0 };
            recent
                && selected
                && (a["serviceWorkerId"].is_null() || a["serviceWorkerId"] == v["serviceWorkerId"])
        })
        .skip(start)
        .take(size)
    {
        if net {
            let r = &v["request"];
            let _ = writeln!(
                out,
                "reqid={id} {} {} [{}]",
                r["method"].as_str().unwrap_or_default(),
                r["url"].as_str().unwrap_or_default(),
                v["response"]["status"].as_u64().map_or_else(
                    || v["error"].as_str().unwrap_or("pending").to_owned(),
                    |n| n.to_string()
                )
            );
        } else {
            let mut entry = v.clone();
            if !flag(a, "includeStackTraces")
                && let Some(o) = entry.as_object_mut()
            {
                o.remove("stackTrace");
            }
            let _ = writeln!(out, "msgid={id} {entry}");
        }
    }
    out
}
fn detail(h: &History, id: Option<u64>) -> Result<Value> {
    h.entries
        .iter()
        .rev()
        .find(|(n, _, _, _)| id.is_none_or(|id| *n == id))
        .map(|(_, _, v, _)| v.clone())
        .context("Entry not found or no longer retained")
}
impl Tab<'_> {
    pub async fn inspect(
        &mut self,
        name: &str,
        a: &Value,
        files: &Files<'_>,
    ) -> Result<ToolOutput> {
        match name {
            "list_console_messages" => {
                Ok(text(self.events(|e| list(&e.console, e.epoch, false, a))?))
            }
            "list_network_requests" => {
                Ok(text(self.events(|e| list(&e.network, e.epoch, true, a))?))
            }
            "get_console_message" => Ok(text(
                self.events(|e| detail(&e.console, a["msgid"].as_u64()))??
                    .to_string(),
            )),
            "get_network_request" => {
                let mut v = self.events(|e| detail(&e.network, a["reqid"].as_u64()))??;
                let request_id = &v["requestId"];
                let body = self
                    .cmd("Network.getResponseBody", json!({"requestId":request_id}))
                    .await;
                if let Some(file) = a["responseFilePath"].as_str() {
                    let r = body?;
                    let s = string(&r, "body")?;
                    if flag(&r, "base64Encoded") {
                        files.save(file, &STANDARD.decode(s)?)?;
                    } else {
                        files.save(file, s.as_bytes())?;
                    }
                    v["responseFilePath"] = json!(file)
                } else if let Ok(mut r) = body {
                    v["body"] = r["body"].take();
                    v["base64Encoded"] = r["base64Encoded"].take();
                }
                if let Some(file) = a["requestFilePath"].as_str() {
                    let data = string(&v["request"], "postData")?;
                    files.save(file, data.as_bytes())?;
                    v["request"]["postData"] = Value::Null;
                }
                for part in ["request", "response"] {
                    if let Some(headers) = v[part]["headers"].as_object_mut() {
                        headers.retain(|k, _| {
                            !matches!(
                                k.to_ascii_lowercase().as_str(),
                                "authorization" | "cookie" | "set-cookie" | "proxy-authorization"
                            )
                        })
                    }
                }
                Ok(text(v.to_string()))
            }
            "take_heapsnapshot" => {
                let path = files.path(string(a, "filePath")?, true)?;
                let file = tempfile::NamedTempFile::new_in(path.parent().context("No parent")?)?;
                self.cmd("HeapProfiler.enable", json!({})).await?;
                let writer = file.reopen()?;
                self.events(|e| {
                    e.heap = Some(writer);
                    e.heap_error = None;
                })?;
                let result = self
                    .cmd(
                        "HeapProfiler.takeHeapSnapshot",
                        json!({"reportProgress":false}),
                    )
                    .await;
                let error = self.events(|e| {
                    e.heap = None;
                    e.heap_error.take()
                })?;
                let _ = self.cmd("HeapProfiler.disable", json!({})).await;
                result?;
                if let Some(err) = error {
                    return Err(err.into());
                }
                ensure!(file.as_file().metadata()?.len() > 0, "Heap snapshot empty");
                file.persist(&path)?;
                Ok(text(format!("Heap snapshot saved to {}", path.display())))
            }
            "get_css_styles" => {
                let id = self.node(string(a, "uid")?)?;
                self.cmd("DOM.enable", json!({})).await?;
                self.cmd("CSS.enable", json!({})).await?;
                self.cmd("DOM.getDocument", json!({"depth":0})).await?;
                let node = self
                    .cmd(
                        "DOM.pushNodesByBackendIdsToFrontend",
                        json!({"backendNodeIds":[id]}),
                    )
                    .await?;
                let mut rules = self
                    .cmd(
                        "CSS.getMatchedStylesForNode",
                        json!({"nodeId":node["nodeIds"][0]}),
                    )
                    .await?;
                let (start, size) = range(a, 10);
                if let Some(all) = rules["matchedCSSRules"].as_array_mut() {
                    let count = all.len();
                    *all = all.drain(..).skip(start).take(size).collect();
                    rules["totalRules"] = json!(count);
                }
                // A compact preview must include the element's own declarations
                // before the browser's inherited user-agent rules.
                let inline = rules.as_object_mut().and_then(|r| r.remove("inlineStyle"));
                Ok(text(match inline {
                    Some(value) => format!("inline: {value}\n{rules}"),
                    None => rules.to_string(),
                }))
            }
            "emulate" => {
                self.emulate(a).await?;
                // The DevTools contract retains viewport, headers, UA and colour until reset.
                let mut current = a.clone();
                for key in ["viewport", "extraHttpHeaders", "userAgent", "colorScheme"] {
                    if current[key].is_null() && !self.page.emulation[key].is_null() {
                        current[key] = self.page.emulation[key].clone();
                    }
                }
                self.page.emulation = current;
                Ok(text("Emulation updated"))
            }
            _ => bail!("Unknown inspection tool"),
        }
    }
    pub async fn emulate(&self, a: &Value) -> Result<()> {
        let kind = a["networkConditions"].as_str().unwrap_or_default();
        let (latency, download, upload) = match kind {
            "Slow 3G" => (2000., 50000, 50000),
            "Fast 3G" | "Slow 4G" => (562.5, 180000, 84375),
            "Fast 4G" => (165., 1012500, 168750),
            _ => (0., -1, -1),
        };
        self.cmd("Network.emulateNetworkConditions",json!({"offline":kind=="Offline","latency":latency,"downloadThroughput":download,"uploadThroughput":upload})).await?;
        self.cmd(
            "Emulation.setCPUThrottlingRate",
            json!({"rate":a["cpuThrottlingRate"].as_f64().unwrap_or(1.)}),
        )
        .await?;
        if let Some(geo) = a["geolocation"].as_str() {
            let (lat, lon) = geo.split_once(',').context("Expected latitude,longitude")?;
            self.cmd("Emulation.setGeolocationOverride",json!({"latitude":lat.trim().parse::<f64>()?,"longitude":lon.trim().parse::<f64>()?,"accuracy":1})).await?;
        } else {
            self.cmd("Emulation.clearGeolocationOverride", json!({}))
                .await?;
        }
        if let Some(ua) = a["userAgent"].as_str() {
            self.cmd("Emulation.setUserAgentOverride", json!({"userAgent":ua}))
                .await?;
        }
        if let Some(s) = a["colorScheme"].as_str() {
            let features = if s == "auto" {
                json!([])
            } else {
                json!([{"name":"prefers-color-scheme","value":s}])
            };
            self.cmd("Emulation.setEmulatedMedia", json!({"features":features}))
                .await?;
        }
        if let Some(s) = a["extraHttpHeaders"].as_str() {
            let headers: Value = if s.is_empty() {
                json!({})
            } else {
                serde_json::from_str(s)?
            };
            ensure!(
                headers
                    .as_object()
                    .is_some_and(|o| o.values().all(Value::is_string)),
                "Invalid extraHttpHeaders"
            );
            self.cmd("Network.setExtraHTTPHeaders", json!({"headers":headers}))
                .await?;
        }
        if let Some(s) = a["viewport"].as_str() {
            let v = s.split(',').collect::<Vec<_>>();
            let mut dim = v[0].split('x');
            let width = dim.next().context("width")?.parse::<u32>()?;
            let height = dim.next().context("height")?.parse::<u32>()?;
            let scale = dim.next().unwrap_or("1").parse::<f64>()?;
            ensure!(width > 0 && height > 0 && scale > 0., "Invalid viewport");
            let mut params = json!({"width":width,"height":height,"deviceScaleFactor":scale,"mobile":v.contains(&"mobile")});
            if v.contains(&"landscape") {
                params["screenOrientation"] = json!({"angle":90,"type":"landscapePrimary"})
            }
            self.cmd("Emulation.setDeviceMetricsOverride", params)
                .await?;
            self.cmd(
                "Emulation.setTouchEmulationEnabled",
                json!({"enabled":v.contains(&"touch")}),
            )
            .await?;
        }
        Ok(())
    }
}
