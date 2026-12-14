//! Short labels for indirect PTC inputs. The worker sees resolved names; the server decides
//! what may enter persistent history and eventually the model's context.
use serde_json::Value;

use super::{private_path, sensitive};

pub(super) fn label(inputs: &Value, text: &str) -> Option<String> {
    let mut label = String::new();
    let mut count = 0;
    for item in inputs.as_array()?.iter().take(4) {
        let Some(hint) = hint(item, text) else {
            continue;
        };
        if count == 3 || label.len() + hint.len() > 160 {
            if !label.is_empty() {
                label.push_str(", …");
            }
            break;
        }
        if count > 0 {
            label.push_str(", ");
        }
        label.push_str(&hint);
        count += 1;
    }
    (!label.is_empty()).then_some(label)
}

fn hint(input: &Value, text: &str) -> Option<String> {
    let path = input["path"].as_str()?;
    if path.len() > 120
        || !path
            .chars()
            .all(|c| c.is_alphanumeric() || "-_. /".contains(c))
        || path
            .split('/')
            .any(|p| matches!(p.trim(), "" | "." | "..") || private_path(p.trim()))
        || sensitive(path)
    {
        return None;
    }
    let op = input["op"].as_str()?;
    match op {
        "read" | "view" => {
            let from = input["from"].as_u64()?;
            let to = input["to"].as_u64()?;
            (from > 0 && from <= to).then(|| format!("{op} {path}:{from}-{to}"))
        }
        "node" | "bun" | "python" | "python3" => {
            let exit = input["exit"].as_i64()?;
            let mut label = format!("{op} {path}");
            // Only repeat an identifier that was actually displayed, not a value from a
            // command whose output the cell kept to itself or redacted before printing.
            if let Some(name) = input["target"].as_str()
                && name.len() <= 40
                && !name.is_empty()
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                && !sensitive(name)
                && text
                    .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
                    .any(|s| s == name)
            {
                label.push(' ');
                label.push_str(name);
            }
            Some(format!("{label} exit={exit}"))
        }
        _ => None,
    }
}
