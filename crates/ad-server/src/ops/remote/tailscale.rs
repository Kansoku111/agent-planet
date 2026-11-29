//! Finding this PC's Tailscale addresses (the old server/remote.js): the network interfaces in
//! Tailscale's range, checked against `tailscale status --json` when the CLI answers.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;

const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

/// Tailscale gives each device an IPv4 address in 100.64.0.0/10 (CGNAT space).
pub fn is_tailnet(address: Ipv4Addr) -> bool {
    let [a, b, ..] = address.octets();
    a == 100 && (64..=127).contains(&b)
}

/// An address of this PC in Tailscale's range, with its interface's name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Candidate {
    pub address: Ipv4Addr,
    pub name: String,
}

/// Another device on the tailnet: a phone has to be among them (and online) to connect.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Peer {
    pub name: String,
    pub os: String,
    pub online: bool,
}

/// What `tailscale status --json` says, as far as remote access needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub running: bool,
    pub ips: Vec<Ipv4Addr>,
    pub dns_name: Option<String>,
    pub peers: Vec<Peer>,
    pub login: Option<String>,
}

#[async_trait]
pub trait Tailscale: Send + Sync + 'static {
    /// This PC's addresses in Tailscale's range, sorted.
    fn candidates(&self) -> Vec<Candidate>;
    /// None when there is no CLI, or it did not answer.
    async fn status(&self) -> Option<Status>;
}

pub fn parse_status(json: &Value) -> Status {
    let me = &json["Self"];
    let dns_name = me["DNSName"]
        .as_str()
        .map(|name| name.trim_end_matches('.').to_ascii_lowercase())
        .filter(|name| !name.is_empty());
    let mut peers: Vec<Peer> = json["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|peers| peers.values())
        .map(|peer| Peer {
            name: peer["HostName"]
                .as_str()
                .filter(|name| !name.is_empty())
                .unwrap_or("?")
                .to_string(),
            os: peer["OS"].as_str().unwrap_or_default().to_string(),
            online: peer["Online"] == true,
        })
        .collect();
    peers.sort_by(|a, b| {
        (b.online, &a.name)
            .partial_cmp(&(a.online, &b.name))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let ips = me["TailscaleIPs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|ip| ip.as_str()?.parse().ok())
        .filter(|ip| is_tailnet(*ip))
        .collect();
    let user = match &me["UserID"] {
        Value::Number(id) => id.to_string(),
        Value::String(id) => id.clone(),
        _ => String::new(),
    };
    Status {
        running: json["BackendState"] == "Running",
        ips,
        dns_name,
        peers,
        login: json["User"][user]["LoginName"].as_str().map(str::to_string),
    }
}

/// The addresses to listen on. When the CLI answered, only the ones it reports (another VPN may
/// use the same range); otherwise only interfaces named after Tailscale.
pub fn pick_addresses(candidates: &[Candidate], status: Option<&Status>) -> Vec<Ipv4Addr> {
    match status {
        Some(status) if !status.ips.is_empty() => candidates
            .iter()
            .filter(|entry| status.ips.contains(&entry.address))
            .map(|entry| entry.address)
            .collect(),
        _ => candidates
            .iter()
            .filter(|entry| entry.name.to_ascii_lowercase().contains("tailscale"))
            .map(|entry| entry.address)
            .collect(),
    }
}

/// The Tailscale of this PC.
pub struct System;

fn commands() -> Vec<PathBuf> {
    let mut commands = Vec::new();
    if cfg!(windows) {
        let programs = std::env::var_os("ProgramFiles")
            .map_or_else(|| PathBuf::from(r"C:\Program Files"), PathBuf::from);
        commands.push(programs.join("Tailscale").join("tailscale.exe"));
    } else if cfg!(target_os = "macos") {
        commands.push("/Applications/Tailscale.app/Contents/MacOS/Tailscale".into());
    }
    commands.push("tailscale".into());
    commands
}

#[async_trait]
impl Tailscale for System {
    fn candidates(&self) -> Vec<Candidate> {
        let interfaces = match if_addrs::get_if_addrs() {
            Ok(interfaces) => interfaces,
            Err(error) => {
                tracing::warn!("cannot list the network interfaces: {error}");
                return Vec::new();
            }
        };
        let mut found: HashMap<Ipv4Addr, String> = HashMap::new();
        for interface in interfaces {
            if interface.is_loopback() {
                continue;
            }
            if let IpAddr::V4(address) = interface.ip()
                && is_tailnet(address)
            {
                found.entry(address).or_insert(interface.name);
            }
        }
        let mut found: Vec<Candidate> = found
            .into_iter()
            .map(|(address, name)| Candidate { address, name })
            .collect();
        found.sort();
        found
    }

    async fn status(&self) -> Option<Status> {
        for command in commands() {
            let mut command = tokio::process::Command::new(command);
            command
                .args(["status", "--json"])
                .stdin(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            command.creation_flags(crate::ops::CREATE_NO_WINDOW);
            let Ok(Ok(output)) = tokio::time::timeout(STATUS_TIMEOUT, command.output()).await
            else {
                continue;
            };
            // A stopped or signed-out Tailscale prints its status and exits non-zero.
            if let Ok(json) = serde_json::from_slice::<Value>(&output.stdout) {
                return Some(parse_status(&json));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn candidate(address: &str, name: &str) -> Candidate {
        Candidate {
            address: address.parse().unwrap(),
            name: name.into(),
        }
    }

    #[test]
    fn only_tailscales_range_counts() {
        for (address, wanted) in [
            ("100.64.0.1", true),
            ("100.127.255.254", true),
            ("100.63.0.1", false),
            ("100.128.0.1", false),
            ("192.168.1.2", false),
            ("127.0.0.1", false),
        ] {
            assert_eq!(is_tailnet(address.parse().unwrap()), wanted, "{address}");
        }
    }

    #[test]
    fn the_cli_decides_which_addresses_are_tailscales() {
        let candidates = [
            candidate("100.70.0.1", "Tailscale"),
            candidate("100.80.0.1", "other-vpn"),
        ];
        let status = parse_status(&json!({
            "BackendState": "Running",
            "Self": { "TailscaleIPs": ["100.80.0.1", "fd7a::1"], "UserID": 42,
                "DNSName": "My-PC.tail1234.ts.net." },
            "User": { "42": { "LoginName": "someone@example.com" } },
            "Peer": {
                "a": { "HostName": "zeta", "OS": "iOS", "Online": true },
                "b": { "HostName": "alpha", "OS": "linux", "Online": false },
                "c": { "HostName": "beta", "OS": "android", "Online": true },
            },
        }));
        assert!(status.running);
        assert_eq!(status.dns_name.as_deref(), Some("my-pc.tail1234.ts.net"));
        assert_eq!(status.login.as_deref(), Some("someone@example.com"));
        let names: Vec<&str> = status.peers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["beta", "zeta", "alpha"]);
        assert_eq!(
            pick_addresses(&candidates, Some(&status)),
            [Ipv4Addr::new(100, 80, 0, 1)]
        );
        assert_eq!(
            pick_addresses(&candidates, None),
            [Ipv4Addr::new(100, 70, 0, 1)]
        );
        assert!(!parse_status(&json!({ "BackendState": "Stopped" })).running);
    }
}
