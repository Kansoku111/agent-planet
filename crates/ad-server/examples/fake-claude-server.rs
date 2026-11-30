//! The fake claude as a program, for this crate's CL tests (see `ad_claude::fake`). It also
//! answers the one-shot run that translates skill descriptions (src/skills/translate.rs).

use std::io::{Read, Write};

use serde_json::{Value, json};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--json-schema") {
        std::process::exit(translate(&args));
    }
    std::process::exit(ad_claude::fake::main());
}

/// `-p --output-format json`: one line of "Japanese" for each description of the list that
/// ends the prompt. A description that says `garble` makes the reply miss one, and one that
/// says `explode` makes the run fail.
fn translate(args: &[String]) -> i32 {
    let mut prompt = String::new();
    if std::io::stdin().read_to_string(&mut prompt).is_err() {
        return 1;
    }
    if let Some(file) = std::env::var_os(ad_claude::fake::LOG_ENV) {
        let line = json!({ "args": args, "translate": prompt });
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file);
        if let Ok(mut log) = log {
            // In one write, so that the lines of two fakes do not mix.
            let _ = log.write_all(format!("{line}\n").as_bytes());
        }
    }
    let list: Vec<String> = prompt
        .rsplit_once("\n\n")
        .and_then(|(_, list)| serde_json::from_str(list).ok())
        .unwrap_or_default();
    if list.iter().any(|text| text.contains("explode")) {
        eprintln!("exploded");
        return 2;
    }
    let mut translations: Vec<Value> = list
        .iter()
        .map(|text| format!("訳: {text}").into())
        .collect();
    if list.iter().any(|text| text.contains("garble")) {
        translations.pop();
    }
    let reply = json!({ "type": "result", "structured_output": { "translations": translations } });
    println!("{reply}");
    0
}
