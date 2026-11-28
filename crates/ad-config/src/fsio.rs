//! Reading and writing the files of the data folder.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

/// Waits before trying a rename again: Windows refuses to replace a file that an
/// antivirus or indexer has open for a moment (the old app's json-file.js).
const RENAME_RETRY_MS: [u64; 8] = [20, 40, 80, 160, 200, 200, 200, 200];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Access {
    /// Whatever the folder gives new files.
    Inherited,
    /// Readable by the current user (and the system) only, for secrets.
    OwnerOnly,
}

/// Replaces `path` with `bytes`, so that a reader sees the old file or the new
/// one and never half of it. The data reaches the disk before the rename: the old
/// app once got a zero-filled settings file out of an OS crash.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], access: Access) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let temp = sibling(path, &format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = write_new(&temp, bytes, access).and_then(|()| rename_with_retry(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    } else {
        sync_folder(path);
    }
    result
}

fn write_new(path: &Path, bytes: &[u8], access: Access) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if access == Access::OwnerOnly {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // Before any content, so that a secret is never readable by anyone else.
    // Failing here fails the save: a secret is not written unprotected.
    if access == Access::OwnerOnly {
        restrict_to_owner(path)?;
    }
    file.write_all(bytes)?;
    file.sync_all()
}

/// The old app's JSON layout: two spaces and a final newline.
pub(crate) fn write_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
    access: Access,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    bytes.push(b'\n');
    write_atomic(path, &bytes, access)
}

/// Makes the rename itself survive a power loss. Windows has no such call.
fn sync_folder(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(folder) = std::fs::File::open(parent)
    {
        let _ = folder.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut waits = RENAME_RETRY_MS.iter();
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let held = matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy
                ) || is_sharing_violation(&error);
                match waits.next() {
                    Some(&wait) if held => std::thread::sleep(Duration::from_millis(wait)),
                    _ => return Err(error),
                }
            }
        }
    }
}

fn is_sharing_violation(error: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
    cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33))
}

/// `settings.json` → `settings.json.<suffix>`.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

/// Renames an unreadable file out of the way, keeping its content for the user,
/// and says where it went. Same naming as the old app (`<name>.corrupt-<ms>`).
pub(crate) fn set_aside(path: &Path) -> io::Result<PathBuf> {
    let stamp = format!("corrupt-{}", ad_core::now_ms());
    let mut target = sibling(path, &stamp);
    let mut number = 1;
    while target.exists() {
        target = sibling(path, &format!("{stamp}-{number}"));
        number += 1;
    }
    rename_with_retry(path, &target)?;
    Ok(target)
}

/// Reads a whole file; `None` when there is none. Other failures stay errors, so
/// that a file that merely cannot be read now is never replaced.
pub(crate) fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// A byte order mark is what some editors add when the user fixes a file by hand.
pub(crate) fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

#[cfg(unix)]
fn restrict_to_owner(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(windows)]
use windows_acl::restrict_to_owner;

/// Windows has no mode bits: new files inherit the folder's access list, which
/// may let other users read them (a drive root often grants Authenticated Users).
/// The old app relied on `%APPDATA%` being private, which does not hold when the
/// data folder is elsewhere, so the credential file gets its own protected list:
/// the current user and SYSTEM, nothing inherited.
#[cfg(windows)]
pub(crate) mod windows_acl {
    use std::ffi::{OsStr, c_void};
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    pub(crate) fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Memory the security functions allocate with `LocalAlloc`.
    pub(crate) struct LocalMemory(pub(crate) *mut c_void);

    impl Drop for LocalMemory {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the pointer came from a function documented to use LocalAlloc.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: opened by OpenProcessToken and closed only here.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub(crate) fn current_user_sid() -> io::Result<String> {
        let mut token: HANDLE = null_mut();
        // SAFETY: a pseudo handle of this process and a valid out pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Handle(token);
        let mut length = 0;
        // SAFETY: asks for the size only.
        unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut length) };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64 elements keep the buffer aligned for TOKEN_USER.
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        // SAFETY: the buffer holds at least `length` bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: on success the buffer starts with a TOKEN_USER whose SID points into it.
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        let mut text: *mut u16 = null_mut();
        // SAFETY: a valid SID and out pointer; the result is freed below.
        if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _memory = LocalMemory(text.cast());
        // SAFETY: a NUL terminated string from the call above.
        let length = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        // SAFETY: `length` units before the NUL are initialized.
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(text, length)
        }))
    }

    pub(crate) fn restrict_to_owner(path: &Path) -> io::Result<()> {
        let sid = current_user_sid()?;
        // A protected list (no inheritance) with full access for the user and SYSTEM.
        let sddl = wide(OsStr::new(&format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)")));
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: a NUL terminated string and a valid out pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let _memory = LocalMemory(descriptor);
        let (mut present, mut defaulted) = (0, 0);
        let mut dacl: *mut ACL = null_mut();
        // SAFETY: `descriptor` is valid while `_memory` lives.
        if unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        if present == 0 || dacl.is_null() {
            return Err(io::Error::other("the access list could not be built"));
        }
        let name = wide(path.as_os_str());
        // SAFETY: the name is NUL terminated and the list outlives the call.
        let status = unsafe {
            SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                dacl,
                null(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    }

    /// The access list of a file in SDDL, to check what was applied.
    #[cfg(test)]
    pub(crate) fn dacl_sddl(path: &Path) -> io::Result<String> {
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
        };
        let name = wide(path.as_os_str());
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: only the descriptor is asked for.
        let status = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _memory = LocalMemory(descriptor);
        let mut text: *mut u16 = null_mut();
        // SAFETY: a valid descriptor; the string is freed below.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let _text = LocalMemory(text.cast());
        // SAFETY: a NUL terminated string from the call above.
        let length = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        // SAFETY: `length` units before the NUL are initialized.
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(text, length)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_a_file_leaves_no_temporary_files() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.json");
        write_atomic(&path, b"one", Access::Inherited).unwrap();
        write_atomic(&path, b"two", Access::OwnerOnly).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[test]
    fn set_aside_keeps_the_content_under_a_new_name() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("settings.json");
        std::fs::write(&path, [0u8; 16]).unwrap();
        let first = set_aside(&path).unwrap();
        std::fs::write(&path, b"x").unwrap();
        let second = set_aside(&path).unwrap();
        assert_ne!(first, second);
        assert!(
            first
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("settings.json.corrupt-")
        );
        assert_eq!(std::fs::read(first).unwrap(), [0u8; 16]);
        assert!(!path.exists());
    }
}
