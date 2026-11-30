//! Windows Firewall for the phone port (the old server/firewall.js). Windows asks about a
//! program only the first time it listens, and only for the network type it was on then: a
//! program allowed on a "Public" network still gets no connections over Tailscale, which Windows
//! treats as "Private". So the app checks the rules for its own port and can add one (with an
//! admin prompt).
//!
//! The rule has its own name, so that it never touches the old app's rule.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use serde::Serialize;

pub const RULE_NAME: &str = "AgentPlanet-Remote-Tailscale";
/// The rule's name before the rename; allowing again replaces it.
const FORMER_RULE_NAME: &str = "AgentDeskPi-Remote-Tailscale";
const RULE_TITLE: &str = "Agent Planet (Tailscale remote access)";
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const ALLOW_TIMEOUT: Duration = Duration::from_secs(120);
/// Windows' "the operation was cancelled by the user": the admin prompt was refused.
const CANCELLED: i32 = 1223;

/// Whether phones get through: the `firewall` of `RemoteAccessState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Allowed,
    /// No rule lets connections in.
    Blocked,
    /// A rule blocks them.
    Denied,
}

#[async_trait]
pub trait Firewall: Send + Sync + 'static {
    /// None when it cannot tell (not Windows, or the check failed).
    async fn check(&self, port: u16, address: &str) -> Option<State>;
    /// Lets phones in; Windows shows its admin prompt. The error is shown to the user.
    async fn allow(&self, port: u16, address: &str) -> Result<(), String>;
}

/// PowerShell reads the curly quotes (U+2018 to U+201B) as quote marks too, so each is doubled.
fn quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201B}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// `-EncodedCommand` takes the script as base64 of UTF-16LE.
fn encode(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Finds the inbound rules that decide whether `program` gets TCP connections on `port` from the
/// network `address` is on: the program's own rules and the app's rule.
fn rules_script(program: &str, port: u16, address: &str) -> String {
    format!(
        "
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$program = {program}
$port = '{port}'
$category = (Get-NetIPAddress -IPAddress {address} | Get-NetConnectionProfile).NetworkCategory.ToString()
$profileName = if ($category -eq 'DomainAuthenticated') {{ 'Domain' }} else {{ $category }}
function Test-Applies($rule) {{
  if ($rule.Enabled.ToString() -ne 'True' -or $rule.Direction.ToString() -ne 'Inbound') {{ return $false }}
  $profiles = $rule.Profile.ToString()
  if ($profiles -ne 'Any' -and $profiles -notmatch $profileName) {{ return $false }}
  $ports = $rule | Get-NetFirewallPortFilter
  if (@('Any', 'TCP', '6') -notcontains $ports.Protocol.ToString()) {{ return $false }}
  $local = @($ports.LocalPort | ForEach-Object {{ $_.ToString() }})
  return ($local -contains 'Any') -or ($local -contains $port)
}}
$rules = @(Get-NetFirewallApplicationFilter -Program $program -ErrorAction SilentlyContinue | Get-NetFirewallRule) +
  @(Get-NetFirewallRule -Name '{RULE_NAME}' -ErrorAction SilentlyContinue)
$rules = @($rules | Where-Object {{ $_ }} | Where-Object {{ Test-Applies $_ }})
",
        program = quote(program),
        address = quote(address),
    )
}

pub fn check_script(program: &str, port: u16, address: &str) -> String {
    format!(
        "{}
$block = @($rules | Where-Object {{ $_.Action.ToString() -eq 'Block' }}).Count
$allow = @($rules | Where-Object {{ $_.Action.ToString() -eq 'Allow' }}).Count
if ($block) {{ 'denied' }} elseif ($allow) {{ 'allowed' }} else {{ 'blocked' }}
",
        rules_script(program, port, address)
    )
}

/// What the elevated PowerShell runs: turns off the rules that block the program there, and adds
/// one for this program, this port and Tailscale addresses only.
pub fn allow_script(program: &str, port: u16, address: &str) -> String {
    format!(
        "{rules}
$rules | Where-Object {{ $_.Action.ToString() -eq 'Block' }} | Disable-NetFirewallRule
Remove-NetFirewallRule -Name '{RULE_NAME}' -ErrorAction SilentlyContinue
Remove-NetFirewallRule -Name '{FORMER_RULE_NAME}' -ErrorAction SilentlyContinue
New-NetFirewallRule -Name '{RULE_NAME}' -DisplayName {title} -Direction Inbound -Action Allow -Profile Any -Program $program -Protocol TCP -LocalPort $port -RemoteAddress '100.64.0.0/10' | Out-Null
",
        rules = rules_script(program, port, address),
        title = quote(RULE_TITLE),
    )
}

/// Starts the elevated PowerShell with `script` and passes on its exit code.
fn elevate_script(powershell: &str, script: &str) -> String {
    format!(
        "
try {{
  $process = Start-Process -FilePath {powershell} -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-EncodedCommand', '{encoded}'
  exit $process.ExitCode
}} catch {{
  exit {CANCELLED}
}}
",
        powershell = quote(powershell),
        encoded = encode(script),
    )
}

/// The arguments that run `script` without showing it a window or a profile.
fn arguments(script: &str) -> [String; 6] {
    [
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-ExecutionPolicy".into(),
        "Bypass".into(),
        "-EncodedCommand".into(),
        encode(script),
    ]
}

/// Windows Firewall for this program.
pub struct Windows {
    pub program: PathBuf,
}

fn powershell() -> PathBuf {
    let root =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// The exit code (-1 when it did not run or did not end in time) and what it printed.
async fn run(script: &str, timeout: Duration) -> (i32, String, String) {
    let mut command = tokio::process::Command::new(powershell());
    command
        .args(arguments(script))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::ops::CREATE_NO_WINDOW);
    match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) => (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ),
        Ok(Err(error)) => (-1, String::new(), error.to_string()),
        Err(_) => (-1, String::new(), "時間内に終わりませんでした".into()),
    }
}

fn program_text(program: &Path) -> String {
    program.to_string_lossy().into_owned()
}

#[async_trait]
impl Firewall for Windows {
    async fn check(&self, port: u16, address: &str) -> Option<State> {
        if !cfg!(windows) {
            return None;
        }
        let script = check_script(&program_text(&self.program), port, address);
        let (_, stdout, _) = run(&script, CHECK_TIMEOUT).await;
        match stdout.trim().lines().last()?.trim() {
            "allowed" => Some(State::Allowed),
            "blocked" => Some(State::Blocked),
            "denied" => Some(State::Denied),
            _ => None,
        }
    }

    async fn allow(&self, port: u16, address: &str) -> Result<(), String> {
        if !cfg!(windows) {
            return Ok(());
        }
        let script = allow_script(&program_text(&self.program), port, address);
        let script = elevate_script(&program_text(&powershell()), &script);
        let (code, _, stderr) = run(&script, ALLOW_TIMEOUT).await;
        match code {
            0 => Ok(()),
            CANCELLED => Err("管理者の確認が取り消されました".into()),
            code => {
                let reason = stderr
                    .trim()
                    .lines()
                    .next()
                    .filter(|line| !line.is_empty())
                    .map_or_else(|| format!("終了コード {code}"), str::to_string);
                Err(format!(
                    "ファイアウォールの設定を変更できませんでした（{reason}）"
                ))
            }
        }
    }
}

// The tests only build the commands: running one would change this PC's firewall.
#[cfg(test)]
mod tests {
    use super::*;

    fn decode(encoded: &str) -> String {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16(&units).unwrap()
    }

    #[test]
    fn every_quote_in_a_value_is_doubled() {
        assert_eq!(quote(r"C:\it's"), r"'C:\it''s'");
        assert_eq!(
            quote("a\u{2019}b\u{2018}"),
            "'a\u{2019}\u{2019}b\u{2018}\u{2018}'"
        );
    }

    #[test]
    fn the_rule_is_for_this_program_port_and_tailscale_only() {
        let script = allow_script(r"C:\Apps\pi's\agent-planet.exe", 47161, "100.70.0.1");
        assert!(script.contains(r"$program = 'C:\Apps\pi''s\agent-planet.exe'"));
        assert!(script.contains("$port = '47161'"));
        assert!(script.contains("-IPAddress '100.70.0.1'"));
        let add = script
            .lines()
            .find(|line| line.starts_with("New-NetFirewallRule"))
            .unwrap();
        for part in [
            "-Name 'AgentPlanet-Remote-Tailscale'",
            "-Direction Inbound -Action Allow",
            "-Program $program -Protocol TCP -LocalPort $port",
            "-RemoteAddress '100.64.0.0/10'",
        ] {
            assert!(add.contains(part), "{part}: {add}");
        }
        // Never the old app's rule.
        assert!(!script.contains("'AgentDesk-Remote-Tailscale'"));
        let check = check_script("p", 47161, "100.70.0.1");
        for changes in ["New-NetFirewallRule", "Remove-NetFirewallRule", "Disable-"] {
            assert!(!check.contains(changes), "the check changes nothing");
        }
    }

    #[test]
    fn the_elevated_script_is_passed_encoded() {
        let inner = allow_script("p", 1, "100.70.0.1");
        let outer = elevate_script("powershell.exe", &inner);
        assert!(outer.contains("-Verb RunAs -Wait"));
        let encoded = outer
            .split("'-EncodedCommand', '")
            .nth(1)
            .and_then(|rest| rest.split('\'').next())
            .unwrap();
        assert_eq!(decode(encoded), inner);
        let run = arguments("Write-Output 'ok'");
        assert_eq!(run[4], "-EncodedCommand");
        assert_eq!(decode(&run[5]), "Write-Output 'ok'");
    }
}
