//! The command line and environment block that `CreateProcessW` takes.

use std::ffi::{OsStr, OsString};

/// One command line of the program and its arguments, quoted by the rules the
/// Microsoft C runtime (and Node, which Claude Code runs on) parses with.
pub fn command_line(program: &str, args: &[String]) -> String {
    let mut line = String::new();
    push_quoted(&mut line, program);
    for arg in args {
        line.push(' ');
        push_quoted(&mut line, arg);
    }
    line
}

fn push_quoted(line: &mut String, arg: &str) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and the quote escaped.
                line.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                line.push('"');
                backslashes = 0;
            }
            _ => {
                line.extend(std::iter::repeat_n('\\', backslashes));
                line.push(ch);
                backslashes = 0;
            }
        }
    }
    line.extend(std::iter::repeat_n('\\', backslashes * 2));
    line.push('"');
}

/// `NAME=value` entries, each ending in NUL, and one more NUL at the end, in
/// the case-insensitive order Windows expects.
#[cfg(windows)]
pub fn environment_block(env: &[(OsString, OsString)]) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    let mut entries: Vec<&(OsString, OsString)> = env.iter().collect();
    entries.sort_by_cached_key(|(name, _)| sort_key(name));
    let mut block = Vec::new();
    for (name, value) in entries {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(not(windows))]
pub fn environment_block(env: &[(OsString, OsString)]) -> Vec<u16> {
    let mut entries: Vec<&(OsString, OsString)> = env.iter().collect();
    entries.sort_by_cached_key(|(name, _)| sort_key(name));
    let mut block = Vec::new();
    for (name, value) in entries {
        block.extend(name.to_string_lossy().encode_utf16());
        block.push(u16::from(b'='));
        block.extend(value.to_string_lossy().encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn sort_key(name: &OsStr) -> String {
    name.to_string_lossy().to_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_only_when_needed() {
        let args = [
            "--model".to_string(),
            "two words".to_string(),
            String::new(),
            r#"say "hi""#.to_string(),
            r"C:\dir with space\".to_string(),
            r#"a\\"b"#.to_string(),
            "line\nbreak".to_string(),
        ];
        assert_eq!(
            command_line(r"C:\Program Files\claude.exe", &args),
            concat!(
                r#""C:\Program Files\claude.exe" --model "two words" "" "say \"hi\"" "#,
                r#""C:\dir with space\\" "a\\\\\"b" "#,
                "\"line\nbreak\""
            )
        );
    }

    #[test]
    fn the_environment_block_is_sorted_without_case_and_double_nul_ended() {
        let env = [("b", "2"), ("A", "1"), ("c", "3")]
            .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let block = environment_block(&env);
        let text = String::from_utf16(&block).unwrap();
        assert_eq!(text, "A=1\0b=2\0c=3\0\0");
        assert_eq!(environment_block(&[]), vec![0, 0]);
    }
}
