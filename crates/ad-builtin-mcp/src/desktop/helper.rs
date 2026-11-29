//! The PowerShell helper (desktop-helper.ps1) that does the Windows calls. It starts on
//! the first call, stays up for the session and talks JSON lines over stdio.
//!
//! A call is not abandoned when the client cancels it: stopping the helper in the middle
//! of a drag would leave the mouse button held down. The old app did not cancel them
//! either.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Split};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const SCRIPT: &str = include_str!("desktop-helper.ps1");
pub(crate) const READY_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How the helper is started. Tests put a script of their own here.
#[derive(Clone, Debug)]
pub struct HelperCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Never the workspace: PowerShell must not pick up files from it.
    pub cwd: PathBuf,
    pub ready_timeout: Duration,
    pub call_timeout: Duration,
}

/// Windows PowerShell 5.1, which every Windows has, running the helper script written to
/// `folder` (PowerShell can only run a script from a file).
pub(crate) fn powershell(folder: &Path) -> anyhow::Result<HelperCommand> {
    let script = folder.join("desktop-helper.ps1");
    write_if_changed(&script, SCRIPT.as_bytes())?;
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let program = PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut args: Vec<OsString> = [
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
    ]
    .map(OsString::from)
    .to_vec();
    args.push(script.into_os_string());
    Ok(HelperCommand {
        program,
        args,
        cwd: folder.to_path_buf(),
        ready_timeout: READY_TIMEOUT,
        call_timeout: CALL_TIMEOUT,
    })
}

/// Several tasks start their own helper from the same file at once, so it is replaced
/// whole, and only when it differs.
fn write_if_changed(file: &Path, content: &[u8]) -> anyhow::Result<()> {
    use anyhow::Context as _;
    if std::fs::read(file).is_ok_and(|old| old == content) {
        return Ok(());
    }
    let folder = file.parent().context("no parent folder")?;
    std::fs::create_dir_all(folder)
        .with_context(|| format!("cannot create {}", folder.display()))?;
    let temporary = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temporary, content)
        .with_context(|| format!("cannot write {}", temporary.display()))?;
    let renamed = std::fs::rename(&temporary, file);
    if let Err(error) = renamed {
        let _ = std::fs::remove_file(&temporary);
        // Another process may have written the same content meanwhile.
        if !std::fs::read(file).is_ok_and(|now| now == content) {
            return Err(error).with_context(|| format!("cannot write {}", file.display()));
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) enum HelperError {
    /// The command failed; the helper can serve the next one.
    Failed(String),
    /// The helper is unusable; the next call starts a new one.
    Broken(String),
}

pub(crate) struct Helper {
    /// Killed when dropped.
    _child: Child,
    stdin: ChildStdin,
    lines: Split<BufReader<ChildStdout>>,
    next_id: u64,
    call_timeout: Duration,
}

impl Helper {
    pub(crate) async fn start(command: &HelperCommand) -> Result<Helper, HelperError> {
        let broken = |message: String| HelperError::Broken(message);
        let mut spawn = Command::new(&command.program);
        spawn
            .args(&command.args)
            .current_dir(&command.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            spawn.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = spawn.spawn().map_err(|error| {
            broken(format!(
                "デスクトップ操作の補助プロセスを起動できませんでした: {error}"
            ))
        })?;
        let (Some(stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(broken("the helper has no pipes".into()));
        };
        tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            while let Ok(read @ 1..) = stderr.read(&mut buffer).await {
                tracing::debug!(
                    "desktop helper: {}",
                    String::from_utf8_lossy(&buffer[..read]).trim()
                );
            }
        });
        let mut helper = Helper {
            _child: child,
            stdin,
            lines: BufReader::new(stdout).split(b'\n'),
            next_id: 1,
            call_timeout: command.call_timeout,
        };
        // A helper that never reports ready would stall every call: it is stopped (by the
        // drop), and the next call starts a new one.
        let ready = async {
            loop {
                let message = helper.read().await?;
                if message["ready"] == Value::Bool(true) {
                    return Ok::<_, HelperError>(());
                }
            }
        };
        let outcome = tokio::time::timeout(command.ready_timeout, ready).await;
        match outcome {
            Ok(Ok(())) => Ok(helper),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(broken(
                "デスクトップ操作の補助プロセスが時間内に起動しませんでした".into(),
            )),
        }
    }

    /// The next JSON line of the helper; other output is only logged.
    async fn read(&mut self) -> Result<Value, HelperError> {
        loop {
            let line = self
                .lines
                .next_segment()
                .await
                .map_err(|error| HelperError::Broken(error.to_string()))?
                .ok_or_else(|| {
                    HelperError::Broken("デスクトップ操作の補助プロセスが終了しました".to_string())
                })?;
            match serde_json::from_slice(&line) {
                Ok(message) => return Ok(message),
                Err(_) => {
                    tracing::debug!("desktop helper: {}", String::from_utf8_lossy(&line).trim())
                }
            }
        }
    }

    pub(crate) async fn call(&mut self, cmd: &str, args: Value) -> Result<Value, HelperError> {
        let id = self.next_id;
        self.next_id += 1;
        let mut request = match args {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        request.insert("id".into(), json!(id));
        request.insert("cmd".into(), json!(cmd));
        let mut line = escape_non_ascii(&Value::Object(request).to_string());
        line.push('\n');
        let call_timeout = self.call_timeout;
        let exchange = async {
            let write = async {
                self.stdin.write_all(line.as_bytes()).await?;
                self.stdin.flush().await
            };
            write
                .await
                .map_err(|error| HelperError::Broken(error.to_string()))?;
            loop {
                let reply = self.read().await?;
                if reply["id"].as_u64() == Some(id) {
                    return Ok(reply);
                }
            }
        };
        let reply = tokio::time::timeout(call_timeout, exchange)
            .await
            .map_err(|_| {
                HelperError::Broken(format!(
                    "デスクトップ操作が時間内に終わりませんでした（{cmd}）"
                ))
            })??;
        if reply["ok"] == Value::Bool(true) {
            return Ok(reply["result"].clone());
        }
        let message = reply["error"]
            .as_str()
            .filter(|message| !message.is_empty())
            .unwrap_or("デスクトップ操作に失敗しました");
        Err(HelperError::Failed(message.to_string()))
    }
}

/// Escapes everything above ASCII, so the text survives any console code page. In JSON
/// such characters only occur inside strings.
fn escape_non_ascii(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for c in json.chars() {
        if c < '\u{7f}' {
            escaped.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                escaped.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_ascii_and_keep_their_text() {
        let text = json!({ "text": "日本語 😀 \u{7f}" }).to_string();
        let escaped = escape_non_ascii(&text);
        assert!(escaped.is_ascii(), "{escaped}");
        let back: Value = serde_json::from_str(&escaped).unwrap();
        assert_eq!(back["text"], "日本語 😀 \u{7f}");
    }

    #[test]
    fn the_script_is_ascii_for_windows_powershell() {
        // Windows PowerShell 5.1 reads a script without a BOM as ANSI.
        assert!(SCRIPT.is_ascii());
    }

    #[test]
    fn the_script_is_written_once_and_replaced_when_it_differs() {
        let folder = std::env::temp_dir().join(format!("ad-desktop-script-{}", std::process::id()));
        let command = powershell(&folder).unwrap();
        let file = folder.join("desktop-helper.ps1");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SCRIPT);
        assert_eq!(command.args.last().unwrap(), file.as_os_str());
        let first = std::fs::metadata(&file).unwrap().modified().unwrap();
        powershell(&folder).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), first);
        std::fs::write(&file, "changed").unwrap();
        powershell(&folder).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SCRIPT);
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
