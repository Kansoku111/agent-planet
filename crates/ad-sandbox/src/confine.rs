//! Command lines for the Linux (bubblewrap) and macOS (Seatbelt) sandboxes.
//!
//! Codex confines with the same two tools. Its Linux sandbox is a helper
//! executable that the host binary has to dispatch to, and its Seatbelt policy
//! also restricts much more than files, so these are small profiles of our own
//! that match what the Windows sandbox limits: writes only. Kept free of
//! platform code so they are tested everywhere.

#![cfg_attr(windows, allow(dead_code))]

use std::path::PathBuf;

/// Arguments for `bwrap`: the whole file system read-only, `writable` folders
/// mounted back read-write.
///
/// `--new-session` and `--die-with-parent` are left out on purpose: the caller
/// starts bwrap in a new session itself so that killing that process group
/// reaches every process, and the parent-death signal is tied to the spawning
/// thread, which may exit while the command still runs.
pub(crate) fn bwrap_args(writable: &[PathBuf], cwd: &str, argv: &[String]) -> Vec<String> {
    let mut args: Vec<String> = [
        "--unshare-pid",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
    ]
    .map(String::from)
    .to_vec();
    for root in writable {
        let root = root.to_string_lossy().into_owned();
        args.extend(["--bind".into(), root.clone(), root]);
    }
    args.extend(["--chdir".into(), cwd.into(), "--".into()]);
    args.extend_from_slice(argv);
    args
}

/// Arguments for `/usr/bin/sandbox-exec`: everything allowed except writes
/// outside `writable`. Folder names are passed as parameters, never pasted into
/// the policy text.
pub(crate) fn seatbelt_args(writable: &[PathBuf], argv: &[String]) -> Vec<String> {
    let mut policy = String::from(
        "(version 1)\n(allow default)\n(deny file-write*)\n\
         (allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\") \
         (subpath \"/dev/fd\"))\n",
    );
    let mut definitions = Vec::with_capacity(writable.len());
    for (index, root) in writable.iter().enumerate() {
        policy.push_str(&format!(
            "(allow file-write* (subpath (param \"WRITABLE_ROOT_{index}\")))\n"
        ));
        definitions.push(format!("-DWRITABLE_ROOT_{index}={}", root.display()));
    }
    let mut args = vec!["-p".to_string(), policy];
    args.extend(definitions);
    args.push("--".into());
    args.extend_from_slice(argv);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bwrap_mounts_everything_read_only_before_the_writable_folders() {
        let args = bwrap_args(
            &[PathBuf::from("/work")],
            "/work",
            &["/bin/bash".into(), "-c".into()],
        );
        let position = |flag: &str| args.iter().position(|arg| arg == flag).unwrap();
        assert!(position("--ro-bind") < position("--bind"));
        assert_eq!(
            args[position("--bind") + 1..position("--bind") + 3],
            ["/work", "/work"]
        );
        assert_eq!(args[position("--") + 1..], ["/bin/bash", "-c"]);
        assert!(!bwrap_args(&[], "/", &[]).contains(&"--bind".to_string()));
    }

    #[test]
    fn seatbelt_denies_writes_and_never_embeds_paths() {
        let nasty = PathBuf::from("/tmp/a\")(allow file-write*)");
        let args = seatbelt_args(std::slice::from_ref(&nasty), &["/bin/sh".into()]);
        assert!(args[1].contains("(deny file-write*)"));
        assert!(!args[1].contains("/tmp/a"));
        assert_eq!(args[2], format!("-DWRITABLE_ROOT_0={}", nasty.display()));
        assert!(!seatbelt_args(&[], &[])[1].contains("WRITABLE_ROOT"));
    }
}
