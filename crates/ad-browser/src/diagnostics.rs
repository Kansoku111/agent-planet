//! DevTools' trace engine and Lighthouse are not CDP commands. No resident worker.
use super::*;
use crate::page::Tab;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{io::Write, path::PathBuf, process::Stdio};
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;

pub(crate) fn node() -> Option<PathBuf> {
    if let Some(file) = std::env::var_os("AGENT_PLANET_NODE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    {
        return (file.is_absolute() && file.is_file()).then_some(file);
    }
    let name = if cfg!(windows) { "node.exe" } else { "node" };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
}

fn package() -> Option<PathBuf> {
    if let Some(bin) =
        std::env::var_os("AGENT_PLANET_CHROME_DEVTOOLS_MCP").filter(|p| !p.is_empty())
    {
        let script = PathBuf::from(bin);
        if !script.is_absolute() || !script.is_file() {
            return None;
        }
        return Some(script.parent()?.parent()?.to_owned());
    }
    let exe = std::env::current_exe().ok()?;
    let app = exe.parent()?;
    // Installed builds never search arbitrary ancestor folders for JavaScript.
    let package = app.join("node_modules/chrome-devtools-mcp/build/src");
    if package.join("third_party/index.js").is_file() {
        return Some(package);
    }
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2)?;
    let local = dev.join("node_modules/chrome-devtools-mcp/build/src");
    if app.join("release.json").is_file() {
        return None;
    }
    // Source launches run an ad-server copy under <home>/app-run to avoid locking
    // the release binary. Resolve libraries against the build tree, never the task.
    let copy = app.ends_with("app-run") && app.join("source.json").is_file();
    let direct = dev
        .join("target")
        .canonicalize()
        .ok()
        .is_some_and(|target| exe.canonicalize().is_ok_and(|p| p.starts_with(target)));
    ((copy || direct) && local.join("third_party/index.js").is_file()).then_some(local)
}
async fn worker(mut req: Value) -> Result<ToolOutput> {
    req["base"] = json!(package().context("診断には chrome-devtools-mcp が必要です")?);
    let mut cmd = tokio::process::Command::new(node().context("診断には Node.js が必要です")?);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child = cmd
        .args(["--input-type=module", "-e", include_str!("diagnostics.mjs")])
        .env_remove("NODE_OPTIONS")
        .env("CHROME_DEVTOOLS_MCP_NO_USAGE_STATISTICS", "1")
        .env("CHROME_DEVTOOLS_MCP_NO_UPDATE_CHECKS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .take()
        .context("diagnostic input")?
        .write_all(req.to_string().as_bytes())
        .await?;
    let output = child.wait_with_output().await?;
    let v: Value = serde_json::from_slice(&output.stdout).context("Diagnostic worker failed")?;
    if let Some(error) = v["error"].as_str() {
        bail!("Diagnostic: {error}")
    }
    Ok(text(string(&v, "output")?.to_owned()))
}
const CATEGORIES: &str = "-*,blink.console,blink.user_timing,loading,devtools.timeline,disabled-by-default-devtools.target-rundown,disabled-by-default-devtools.timeline.frame,disabled-by-default-devtools.timeline.stack,disabled-by-default-devtools.timeline,disabled-by-default-devtools.v8-source-rundown-sources,disabled-by-default-devtools.v8-source-rundown,disabled-by-default-layout_shift.debug,disabled-by-default-v8.inspector,disabled-by-default-v8.cpu_profiler.hires,disabled-by-default-lighthouse,v8.execute,v8,cppgc,navigation,rail,disabled-by-default-v8.cpu_profiler,disabled-by-default-devtools.screenshot";
impl Tab<'_> {
    async fn read_trace(&self) -> Result<NamedTempFile> {
        let mut changes = self.wire.changes.clone();
        self.cmd("Tracing.end", json!({})).await?;
        let handle = loop {
            if let Some(id) = self.events(|e| e.trace.take())? {
                break id;
            }
            changes.changed().await?
        };
        let mut file = NamedTempFile::new()?;
        let result = async {
            loop {
                let r = self
                    .cmd("IO.read", json!({"handle":handle,"size":524288}))
                    .await?;
                let s = string(&r, "data")?;
                if flag(&r, "base64Encoded") {
                    file.write_all(&STANDARD.decode(s)?)?
                } else {
                    file.write_all(s.as_bytes())?
                }
                if flag(&r, "eof") {
                    break;
                }
            }
            Ok(file)
        }
        .await;
        let _ = self.cmd("IO.close", json!({"handle":handle})).await;
        result
    }
    pub async fn diagnose(
        &mut self,
        name: &str,
        a: &Value,
        files: &Files<'_>,
    ) -> Result<ToolOutput> {
        if name == "lighthouse_audit" {
            let tmp = tempfile::tempdir()?;
            let dir = if let Some(s) = a["outputDirPath"].as_str() {
                let dir = files.path(s, true)?;
                std::fs::create_dir_all(&dir)?;
                dir
            } else {
                tmp.path().to_owned()
            };
            let out = worker(json!({
                "action":name,"url":self.wire.url,"target":self.page.target,"dir":dir,
                "mode":a["mode"],"device":a["device"]
            }))
            .await;
            if self.page.emulation.is_object() {
                self.emulate(&self.page.emulation).await?;
            }
            if out.is_ok() && a["outputDirPath"].is_null() {
                self.page.reports = Some(tmp);
            }
            return out;
        }
        if name == "performance_start_trace" {
            ensure!(!self.page.recording, "Already recording this page");
            ensure!(
                node().is_some() && package().is_some(),
                "診断には Node.js と chrome-devtools-mcp が必要です"
            );
            self.cmd(
                "Tracing.start",
                json!({"categories":CATEGORIES,"transferMode":"ReturnAsStream"}),
            )
            .await?;
            self.page.recording = true;
            if a["reload"] != false
                && let Err(e) = self.navigate(&json!({"type":"reload"})).await
            {
                let _ = self.read_trace().await;
                self.page.recording = false;
                return Err(e);
            }
            if a["autoStop"] == false {
                return Ok(text("Recording. Use performance_stop_trace to stop."));
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        if name != "performance_analyze_insight" {
            ensure!(self.page.recording, "No trace recording on this page");
            self.page.recording = false;
            let trace = self.read_trace().await?;
            if let Some(s) = a["filePath"].as_str() {
                let dest = files.path(s, true)?;
                let mut input = trace.reopen()?;
                let mut output = NamedTempFile::new_in(dest.parent().context("No folder")?)?;
                if s.ends_with(".gz") {
                    let mut gz =
                        flate2::write::GzEncoder::new(&mut output, flate2::Compression::default());
                    std::io::copy(&mut input, &mut gz)?;
                    gz.finish()?;
                } else {
                    std::io::copy(&mut input, &mut output)?;
                }
                output.persist(dest)?;
            }
            self.page.trace = Some(trace);
        }
        let trace = self
            .page
            .trace
            .as_ref()
            .context("No trace recorded on this page")?;
        worker(json!({"action":name,"file":trace.path(),"set":a["insightSetId"],"insight":a["insightName"],"cpu":self.page.emulation["cpuThrottlingRate"],"network":self.page.emulation["networkConditions"]})).await
    }
}
