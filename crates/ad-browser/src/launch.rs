//! Starting a browser that outlives this process and keeps nothing of it open.
//!
//! Windows gives a new process every inheritable handle of its parent, not only the three
//! it is given as stdio, and `std::process` cannot turn that off in stable Rust. A browser
//! that inherited them would hold open the pipes this process was started with: for
//! `ad-server mcp chrome` that is the MCP connection, which its client would never see
//! end. So on Windows the browser is started with `CreateProcessW` and no inheritance.

use std::ffi::OsString;
use std::path::Path;

/// Starts `program` on its own; its process id.
#[cfg(unix)]
pub(super) fn start_detached(program: &Path, args: &[OsString]) -> std::io::Result<u32> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let id = child.id();
    // Reaped if it ever ends while this process runs.
    std::thread::spawn(move || child.wait());
    Ok(id)
}

/// Starts `program` on its own; its process id.
#[cfg(windows)]
pub(super) fn start_detached(program: &Path, args: &[OsString]) -> std::io::Result<u32> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    let terminated = |text: &std::ffi::OsStr| -> std::io::Result<Vec<u16>> {
        let mut units: Vec<u16> = text.encode_wide().collect();
        if units.contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        units.push(0);
        Ok(units)
    };
    // The program is named apart from the command line, so nothing is searched for.
    let application = terminated(program.as_os_str())?;
    let mut line = Vec::new();
    for word in std::iter::once(program.as_os_str()).chain(args.iter().map(|arg| arg.as_os_str())) {
        let word = terminated(word)?;
        append_argument(&mut line, &word[..word.len() - 1]);
    }
    line.push(0);
    // The browser's own folder: staying in the caller's would keep a task's folder from
    // being removed for as long as the browser runs.
    let folder = program
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .map(|folder| terminated(folder.as_os_str()))
        .transpose()?;

    let start = |flags: u32| -> std::io::Result<u32> {
        // `CreateProcessW` may write into the command line.
        let mut line = line.clone();
        // SAFETY: both are plain C structures for which all zeroes is the empty value.
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = size_of::<STARTUPINFOW>() as u32;
        // SAFETY: as above.
        let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: every string is NUL-terminated and lives past the call, `line` is
        // writable, and the two structures are valid for the whole call.
        let started = unsafe {
            CreateProcessW(
                application.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                FALSE,
                flags,
                null_mut(),
                folder.as_ref().map_or(null(), |folder| folder.as_ptr()),
                &startup,
                &mut process,
            )
        };
        if started == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so both handles are open and this code's to close.
        unsafe {
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
        }
        Ok(process.dwProcessId)
    };
    let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    // Leaving the caller's job keeps the browser open after the caller ends; a job that
    // does not allow it refuses the whole start.
    match start(flags | CREATE_BREAKAWAY_FROM_JOB) {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => start(flags),
        other => other,
    }
}

/// Adds one word to a Windows command line, quoted so that the Microsoft C runtime reads
/// back exactly this word.
#[cfg(windows)]
fn append_argument(line: &mut Vec<u16>, word: &[u16]) {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    const SPACE: u16 = b' ' as u16;
    if !line.is_empty() {
        line.push(SPACE);
    }
    let plain = !word.is_empty()
        && !word
            .iter()
            .any(|unit| [SPACE, QUOTE, b'\t' as u16].contains(unit));
    if plain {
        line.extend_from_slice(word);
        return;
    }
    line.push(QUOTE);
    let mut backslashes = 0;
    for &unit in word {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                // The backslashes before a quote are doubled, and the quote escaped.
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    // So are those before the closing quote.
    line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
    line.push(QUOTE);
}

#[cfg(all(test, windows))]
mod tests {
    use std::io::Read as _;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    use super::*;

    /// Writes the arguments it got to the file its first one names, then stays alive until
    /// the file `<that file>.stop` appears (ten seconds at most).
    const CHILD: &str = "const fs = require('fs'); const [out, ...rest] = process.argv.slice(1); \
        fs.writeFileSync(out + '.tmp', JSON.stringify({ rest, cwd: process.cwd() })); \
        fs.renameSync(out + '.tmp', out); const end = Date.now() + 10000; \
        setInterval(() => { if (fs.existsSync(out + '.stop') || Date.now() > end) process.exit(0) }, 20)";

    fn wait_for(file: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(text) = std::fs::read_to_string(file) {
                return text;
            }
            assert!(Instant::now() < deadline, "no {}", file.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_started_program_gets_the_words_and_none_of_the_handles() {
        let node = crate::diagnostics::node().expect("this test needs Node.js");
        let folder = std::env::temp_dir().join(format!("ad-chrome launch {}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let out: PathBuf = folder.join("seen.json");
        // An inheritable pipe, like the ones this process may have been started with.
        let (mut reader, writer) = std::io::pipe().unwrap();
        // SAFETY: the handle is the open writer's.
        let marked = unsafe {
            SetHandleInformation(
                writer.as_raw_handle(),
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            )
        };
        assert_ne!(marked, 0);
        let words = [
            "--user-data-dir=C:\\a folder\\profile",
            "ends with a backslash\\",
            "ends with two \\\\",
            "say \"hello\" and \\\"this\\\"",
            "",
            "tab\there",
            "日本語 の フォルダー",
            "plain\\path",
        ];
        let mut args: Vec<OsString> = ["-e", CHILD, "--"].map(OsString::from).to_vec();
        args.push(out.clone().into_os_string());
        args.extend(words.map(OsString::from));
        start_detached(&node, &args).unwrap();
        let seen: serde_json::Value = serde_json::from_str(&wait_for(&out)).unwrap();

        // The program is still running, yet the pipe ends once this process lets go.
        drop(writer);
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut rest = Vec::new();
            let _ = done.send(reader.read_to_end(&mut rest).map(|_| rest));
        });
        let end = ended.recv_timeout(Duration::from_secs(5));
        std::fs::write(folder.join("seen.json.stop"), "").unwrap();
        assert!(
            matches!(&end, Ok(Ok(rest)) if rest.is_empty()),
            "the started program holds the pipe: {end:?}"
        );
        assert_eq!(seen["rest"], serde_json::json!(words));
        assert_eq!(
            Path::new(seen["cwd"].as_str().unwrap()),
            node.parent().unwrap()
        );
        // It may take a moment to exit and let the folder go.
        for _ in 0..100 {
            if std::fs::remove_dir_all(&folder).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_program_that_is_not_there_is_an_error() {
        let missing = std::env::temp_dir().join("ad-no-such-browser.exe");
        let error = start_detached(&missing, &[]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }
}
