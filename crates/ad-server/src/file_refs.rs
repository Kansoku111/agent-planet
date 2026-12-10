//! Files the agent mentions in its answers (the old server/file-refs.js): which path a
//! reference means, and whether opening it would run a program.

use std::path::{Component, Path, PathBuf, Prefix};

use percent_encoding::percent_decode_str;

/// Extensions never launched directly: opening them would run a program.
const RUNNABLE: &[&str] = &[
    "exe",
    "com",
    "bat",
    "cmd",
    "ps1",
    "psm1",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "wsh",
    "msi",
    "msp",
    "scr",
    "hta",
    "lnk",
    "url",
    "pif",
    "cpl",
    "jar",
    "reg",
    "app",
    "command",
    "sh",
    "appref-ms",
    // Scripts an installed interpreter runs when opened, and installers or system handlers.
    "py",
    "pyw",
    "pyz",
    "pyzw",
    "rb",
    "rbw",
    "pl",
    "php",
    "ahk",
    "au3",
    "ws",
    "psd1",
    "ps1xml",
    "msix",
    "msixbundle",
    "appx",
    "appxbundle",
    "application",
    "xbap",
    "gadget",
    "inf",
    "msc",
    "mst",
    "scf",
    "settingcontent-ms",
    "diagcab",
    "library-ms",
    "search-ms",
    // Compiled Python, help that runs its scripts, scriptlets, Java Web Start, Excel add-ins,
    // a Windows Sandbox that runs its logon command, and more installers.
    "pyc",
    "pyo",
    "chm",
    "wsc",
    "sct",
    "jnlp",
    "xll",
    "wsb",
    "psc1",
    "appinstaller",
    "msu",
    "vsix",
    "ppkg",
];

/// A path a reference may mean, with the line it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub file: PathBuf,
    pub line: Option<u64>,
}

/// A reference that exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub file: PathBuf,
    pub line: Option<u64>,
    pub directory: bool,
}

/// Decoration around a path: quotes, backticks and trailing punctuation. A `)` is only
/// decoration when it has no `(` to close, so `New folder (2)` survives.
fn strip_tail(mut value: &str) -> &str {
    loop {
        let next = value.trim_end_matches(['`', '\'', '"', '>', ',', '.', ';', ':']);
        if next.len() != value.len() {
            value = next;
        } else if value.ends_with(')') && value.matches(')').count() > value.matches('(').count() {
            value = &value[..value.len() - 1];
        } else {
            return value;
        }
    }
}

/// As `decodeURIComponent`: None for a broken escape or bytes that are not UTF-8.
fn decode(text: &str) -> Option<String> {
    let broken = text.split('%').skip(1).any(|rest| {
        !matches!(rest.as_bytes(), [a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit())
    });
    if broken {
        return None;
    }
    percent_decode_str(text)
        .decode_utf8()
        .ok()
        .map(|decoded| decoded.into_owned())
}

/// The path of a `file://` URL on this PC (as `fileURLToPath`, which drops a query or a
/// `#fragment`). None for other hosts and paths it refuses.
fn file_url_path(url: &str) -> Option<String> {
    let rest = url.get("file://".len()..)?.replace('\\', "/");
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, "/"),
    };
    let drive = |text: &str| matches!(text.as_bytes(), [letter, b':' | b'|'] if letter.is_ascii_alphabetic());
    // `file://C:/x` has no host: the drive letter starts the path.
    let path = if drive(host) {
        format!("/{host}{path}")
    } else if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        path.to_string()
    } else {
        return None;
    };
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2f") || (cfg!(windows) && lower.contains("%5c")) {
        return None;
    }
    let decoded = decode(&path)?;
    if !cfg!(windows) {
        return Some(decoded);
    }
    let local = decoded.strip_prefix('/')?;
    let bytes = local.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        .then(|| local.replace('/', "\\"))
}

/// Whether `text` starts with a URL scheme that is not a file: `http:`, or any `x://`.
fn is_url(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("http:") || lower.starts_with("https:") {
        return true;
    }
    let Some((scheme, _)) = lower.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
}

/// `src/a.ts:42`, `src/a.ts:42:7`, `src/a.ts:42-50` or `src/a.ts#L42-L50`: the path and the line.
fn with_line(text: &str) -> Option<(&str, u64)> {
    let digits = |text: &str| -> usize { text.bytes().take_while(u8::is_ascii_digit).count() };
    // Whether the whole of `suffix` names a line; then the line.
    let line_of = |suffix: &str| -> Option<u64> {
        if let Some(rest) = suffix.strip_prefix(':') {
            let count = digits(rest);
            let (line, mut tail) = rest.split_at(count);
            if let Some(range) = tail.strip_prefix('-')
                && digits(range) > 0
            {
                tail = &range[digits(range)..];
            }
            if let Some(column) = tail.strip_prefix(':')
                && digits(column) > 0
            {
                tail = &column[digits(column)..];
            }
            return (count > 0 && tail.is_empty())
                .then(|| line.parse().ok())
                .flatten();
        }
        let rest = suffix.strip_prefix("#L")?;
        let count = digits(rest);
        let (line, mut tail) = rest.split_at(count);
        if let Some(range) = tail.strip_prefix('-') {
            let range = range.strip_prefix('L').unwrap_or(range);
            if digits(range) > 0 {
                tail = &range[digits(range)..];
            }
        }
        (count > 0 && tail.is_empty())
            .then(|| line.parse().ok())
            .flatten()
    };
    // The shortest path whose rest is a line.
    let (at, line) = text
        .match_indices([':', '#'])
        .find_map(|(at, _)| line_of(&text[at..]).map(|line| (at, line)))?;
    (at > 0).then(|| (&text[..at], line))
}

/// `path` with `.` and `..` resolved as text, as `path.normalize` does.
fn normalize(path: &Path) -> PathBuf {
    let mut parts: Vec<Component> = Vec::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => parts.push(part),
            },
            _ => parts.push(part),
        }
    }
    parts.iter().collect()
}

/// Whether `file`, as it would be opened, leaves the local drives on Windows: a share or a
/// device (`\\server\share`, `\\?\UNC\…`, `\\.\…`), or an NT path (`\??\…`, which Windows
/// opens as written, `\??\UNC\server\…` included). `/??/UNC/…` is the last one once
/// normalized. `\\?\C:\…` is a local drive written the long way, as for ad-codex's references.
pub(crate) fn names_another_place(file: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let mut parts = file.components();
    match parts.next() {
        Some(Component::Prefix(prefix)) => {
            !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        }
        Some(Component::RootDir) => parts.next() == Some(Component::Normal("??".as_ref())),
        _ => false,
    }
}

/// `/c/Users/...` (Git Bash) as `c:/Users/...`.
fn git_bash_path(text: &str) -> Option<String> {
    match text.as_bytes() {
        [b'/', drive, b'/', ..] if drive.is_ascii_alphabetic() => {
            Some(format!("{}:{}", *drive as char, &text[2..]))
        }
        _ => None,
    }
}

/// Where a reference may point, most likely first. References come as the agent wrote them:
/// relative to the workspace or absolute, with `/` or `\`, as a `file://` URL, wrapped in quotes
/// or backticks, or with a line. Network (UNC) paths are never looked up.
pub fn candidates(
    reference: &str,
    workspace: Option<&Path>,
    home: Option<&Path>,
) -> Vec<Candidate> {
    let raw = reference.trim();
    if raw.is_empty() || raw.encode_utf16().count() > 1024 || raw.contains(['\0', '\r', '\n']) {
        return Vec::new();
    }
    let text = raw.trim_start_matches(['`', '\'', '"', '<']);
    let literal = text.trim_end_matches(['`', '\'', '"', '>']);
    if literal.is_empty() {
        return Vec::new();
    }
    // An unwrapped path may end in an apostrophe or backtick that belongs to the file name:
    // that reading comes first.
    let mut bases = if raw == text {
        vec![raw, literal]
    } else {
        vec![literal]
    };
    bases.push(strip_tail(text));
    // A leading `(` is decoration in "(src/a.ts)" but part of the name in "(1) a.txt": the
    // literal name first.
    let mut starts: Vec<&str> = Vec::new();
    for base in bases {
        let bare = base
            .starts_with('(')
            .then(|| strip_tail(base.trim_start_matches('(')));
        for start in std::iter::once(base).chain(bare) {
            if !start.is_empty() && !starts.contains(&start) {
                starts.push(start);
            }
        }
    }
    let mut texts: Vec<String> = Vec::new();
    for start in starts {
        let is_file_url = start
            .get(.."file://".len())
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file://"));
        if is_file_url {
            let Some(path) = file_url_path(start) else {
                return Vec::new();
            };
            texts.push(path);
            continue;
        }
        if is_url(start) {
            return Vec::new();
        }
        // The path as written comes first; a URL-encoded reading is only a fallback.
        texts.push(start.to_string());
        if let Some(decoded) = decode(start).filter(|decoded| decoded != start) {
            texts.push(decoded);
        }
    }
    let unc = |text: &String| matches!(text.as_bytes(), [b'/' | b'\\', b'/' | b'\\', ..]);
    if texts.iter().any(unc) {
        return Vec::new();
    }
    let workspace = workspace
        .filter(|workspace| !workspace.as_os_str().is_empty())
        .and_then(|workspace| std::path::absolute(workspace).ok())
        .map(|workspace| normalize(&workspace));
    let mut found: Vec<Candidate> = Vec::new();
    for mut value in texts {
        if let Some(home) = home
            && (value == "~" || value.starts_with("~/") || value.starts_with("~\\"))
        {
            let rest = value[1..].trim_start_matches(['/', '\\']);
            value = home.join(rest).to_string_lossy().into_owned();
        }
        if cfg!(windows)
            && let Some(path) = git_bash_path(&value)
        {
            value = path;
        }
        let forms = [(value.as_str(), None)]
            .into_iter()
            .chain(with_line(&value).map(|(path, line)| (path, Some(line))));
        for (path, line) in forms {
            let path = Path::new(path);
            // A rooted path ("/x" on Windows too) does not belong to the workspace.
            let file = if path.has_root() {
                normalize(path)
            } else if let Some(workspace) = &workspace {
                normalize(&workspace.join(path))
            } else {
                continue;
            };
            if names_another_place(&file) {
                return Vec::new();
            }
            let candidate = Candidate { file, line };
            if !found.contains(&candidate) {
                found.push(candidate);
            }
        }
    }
    found
}

/// The first candidate that exists, with what it is. Blocking.
pub fn resolve(reference: &str, workspace: Option<&Path>, home: Option<&Path>) -> Option<Resolved> {
    candidates(reference, workspace, home)
        .into_iter()
        .find_map(|candidate| {
            let meta = std::fs::metadata(&candidate.file).ok()?;
            Some(Resolved {
                file: candidate.file,
                line: candidate.line,
                directory: meta.is_dir(),
            })
        })
}

fn runnable_name(file: &Path) -> bool {
    let Some(name) = file.file_name().map(|name| name.to_string_lossy()) else {
        return false;
    };
    // Windows drops trailing dots and spaces: `a.exe.` opens a.exe.
    let name = if cfg!(windows) {
        name.trim_end_matches(['.', ' '])
    } else {
        &name
    };
    // `a.exe::$DATA` names a stream of a.exe.
    if cfg!(windows) && name.contains(':') {
        return true;
    }
    // What follows the last dot, even at the start of the name: Windows opens `.bat` as a
    // batch file, where `Path::extension` sees no extension at all. Elsewhere too, so that a
    // name like `.sh` is shown in its folder rather than opened.
    name.rsplit_once('.')
        .is_some_and(|(_, extension)| RUNNABLE.contains(&extension.to_ascii_lowercase().as_str()))
}

/// Whether opening `file` could start a program. The name the file system knows it by is checked
/// too (a short name or a link can hide the extension), which the old app did not. Blocking.
pub fn is_runnable(file: &Path) -> bool {
    runnable_name(file) || std::fs::canonicalize(file).is_ok_and(|real| runnable_name(&real))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(reference: &str) -> Vec<(String, Option<u64>)> {
        let workspace = if cfg!(windows) { "C:\\work" } else { "/work" };
        let home = if cfg!(windows) { "C:\\me" } else { "/me" };
        candidates(reference, Some(Path::new(workspace)), Some(Path::new(home)))
            .into_iter()
            .map(|candidate| {
                let file = candidate.file.to_string_lossy().replace('\\', "/");
                (file, candidate.line)
            })
            .collect()
    }

    fn at(path: &str) -> String {
        if cfg!(windows) {
            format!("C:{path}")
        } else {
            path.to_string()
        }
    }

    #[test]
    fn decorations_lines_and_encodings_are_read() {
        assert_eq!(
            files("`src/a.ts:42`"),
            [
                (at("/work/src/a.ts:42"), None),
                (at("/work/src/a.ts"), Some(42))
            ]
        );
        assert_eq!(files("src/a.ts#L3-L9.").last().unwrap().1, Some(3));
        assert_eq!(
            files("src/a.ts:3:7").last().unwrap(),
            &(at("/work/src/a.ts"), Some(3))
        );
        // The literal name comes before the one without brackets.
        let bracketed = files("(src/a.ts)");
        assert_eq!(bracketed[0].0, at("/work/(src/a.ts)"));
        assert!(bracketed.contains(&(at("/work/src/a.ts"), None)));
        assert!(files("New folder (2)").contains(&(at("/work/New folder (2)"), None)));
        assert_eq!(
            files("a%20b.txt"),
            [(at("/work/a%20b.txt"), None), (at("/work/a b.txt"), None)]
        );
        assert_eq!(files("../x/./y"), [(at("/x/y"), None)]);
        assert_eq!(files("~/n.txt")[0].0, at("/me/n.txt"));
    }

    #[test]
    fn urls_and_network_paths_are_not_looked_up() {
        for reference in [
            "https://example.com/a",
            "ftp://host/a",
            "file://server/share/a",
            "\\\\server\\share\\a",
            "//server/share/a",
            "%2F%2Fserver%2Fshare",
            "",
            "a\nb",
        ] {
            assert_eq!(files(reference), [], "{reference:?}");
        }
        if cfg!(windows) {
            assert_eq!(
                files("file:///C:/a%20b/c.txt#L4"),
                [(String::from("C:/a b/c.txt"), None)]
            );
            assert_eq!(files("file://localhost/D:/x")[0].0, "D:/x");
            assert_eq!(files("/d/x/y")[0].0, "d:/x/y");
            for reference in [
                "/??/UNC/h/s/a.png",
                "\\??\\UNC\\h\\s\\a.png",
                "/??\\UNC/h\\s/a.png",
                "/xy/../??/UNC/h/s/a.png",
                "%2F%3F%3F%2FUNC%2Fh%2Fs%2Fa.png",
                "\\\\?\\UNC\\h\\s\\a.png",
                "\\\\.\\pipe\\a",
                "\\\\?\\Volume{0}\\a",
            ] {
                assert_eq!(files(reference), [], "{reference:?}");
            }
            assert!(names_another_place(Path::new("\\\\?\\UNC\\h\\s\\a")));
            assert!(names_another_place(Path::new("\\\\.\\C:\\a")));
            assert!(names_another_place(Path::new("\\??\\C:\\a")));
            assert!(!names_another_place(Path::new("\\\\?\\C:\\a")));
            assert!(!names_another_place(Path::new("C:\\??\\a")));
            assert!(!names_another_place(Path::new("\\x\\??")));
        } else {
            assert_eq!(
                files("file:///a%20b/c.txt#L4"),
                [(String::from("/a b/c.txt"), None)]
            );
        }
    }

    #[test]
    fn programs_are_recognised() {
        for name in [
            "a.exe",
            "b.PS1",
            "c.settingcontent-ms",
            "d.sh",
            "e.CHM",
            "f.pyc",
            "g.appinstaller",
            "h.wsb",
            ".bat",
            ".EXE",
            ".sh",
        ] {
            assert!(runnable_name(Path::new(name)), "{name}");
        }
        for name in ["a.txt", ".gitignore", "exe", "report.pdf", "a.exe.txt"] {
            assert!(!runnable_name(Path::new(name)), "{name}");
        }
        if cfg!(windows) {
            assert!(runnable_name(Path::new("a.exe.")));
            assert!(runnable_name(Path::new("a.exe ")));
            assert!(runnable_name(Path::new("dir\\a.txt:evil.exe")));
            assert!(runnable_name(Path::new(".bat.")));
            assert!(runnable_name(Path::new("dir\\.cmd ")));
        }
    }
}
