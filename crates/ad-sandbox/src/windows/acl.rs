// Derived from OpenAI Codex, codex-rs/windows-sandbox-rs/src/acl.rs
// (Apache-2.0, commit 065e18b04021008e2e7d504db8dc50275f589f73).
// Modified for Agent Desk Pi: only the writable-root grant and its removal,
// with errors reported instead of ignored. See THIRD_PARTY_NOTICES.md.

//! The access entries that let a sandboxed command write below a folder.

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, anyhow};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GetSecurityInfo, REVOKE_ACCESS, SE_FILE_OBJECT, SET_ACCESS,
    SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
    INHERIT_ONLY_ACE, OBJECT_INHERIT_ACE,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
    WRITE_DAC,
};

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

/// FILE_DELETE_CHILD is deliberately absent: deleting goes through each
/// object's own DELETE right, which this entry grants.
const WRITE_MASK: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE;

fn open(path: &Path, access: u32) -> std::io::Result<std::fs::File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        // Needed to open a directory.
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// A folder's access list, with the Windows allocation that holds it.
struct Dacl {
    acl: *mut ACL,
    descriptor: *mut c_void,
}

impl Dacl {
    fn read(file: &std::fs::File, path: &Path) -> Result<Self> {
        let mut acl: *mut ACL = ptr::null_mut();
        let mut descriptor: *mut c_void = ptr::null_mut();
        // SAFETY: the handle was opened with READ_CONTROL.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut acl,
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(anyhow!(
                "GetSecurityInfo failed for {}: {status}",
                path.display()
            ));
        }
        Ok(Self { acl, descriptor })
    }

    /// True when an entry that applies to the folder itself already grants
    /// `sid` the full write mask and is inherited by its children.
    fn grants_write(&self, sid: *mut c_void) -> bool {
        if self.acl.is_null() {
            return false;
        }
        // SAFETY: `acl` is a valid ACL owned by `descriptor`; ACE pointers
        // come from GetAce within its entry count.
        unsafe {
            let mut info: ACL_SIZE_INFORMATION = std::mem::zeroed();
            if GetAclInformation(
                self.acl,
                ptr::from_mut(&mut info).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            ) == 0
            {
                return false;
            }
            (0..info.AceCount).any(|index| {
                let mut ace: *mut c_void = ptr::null_mut();
                if GetAce(self.acl, index, &mut ace) == 0 {
                    return false;
                }
                let header = &*ace.cast::<ACE_HEADER>();
                if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
                    return false;
                }
                let flags = u32::from(header.AceFlags);
                let inheritable = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;
                if flags & INHERIT_ONLY_ACE != 0 || flags & inheritable != inheritable {
                    return false;
                }
                let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
                let ace_sid = ptr::addr_of!((*allowed).SidStart)
                    .cast_mut()
                    .cast::<c_void>();
                (*allowed).Mask & WRITE_MASK == WRITE_MASK && EqualSid(ace_sid, sid) != 0
            })
        }
    }

    /// Applies one change for `sid` and writes the result back. Windows then
    /// propagates inheritable entries to everything below the folder.
    fn update(
        &self,
        file: &std::fs::File,
        sid: *mut c_void,
        mode: i32,
        mask: u32,
    ) -> Result<(), u32> {
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: mask,
            grfAccessMode: mode,
            grfInheritance: CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: sid.cast(),
            },
        };
        let mut updated: *mut ACL = ptr::null_mut();
        // SAFETY: `entry`, its SID and the old ACL are valid for the call.
        let status = unsafe { SetEntriesInAclW(1, &entry, self.acl, &mut updated) };
        if status != ERROR_SUCCESS {
            return Err(status);
        }
        // SAFETY: the handle was opened with WRITE_DAC and `updated` is valid.
        let status = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                updated,
                ptr::null(),
            )
        };
        // SAFETY: allocated by SetEntriesInAclW.
        unsafe { LocalFree(updated.cast()) };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(status)
        }
    }
}

impl Drop for Dacl {
    fn drop(&mut self) {
        // SAFETY: allocated by GetSecurityInfo.
        unsafe { LocalFree(self.descriptor) };
    }
}

/// Why a folder could not be prepared, in terms a user can act on.
fn grant_error(path: &Path, code: Option<u32>, detail: String) -> anyhow::Error {
    if code == Some(ERROR_ACCESS_DENIED) {
        anyhow!(
            "サンドボックスを準備できません: {} のアクセス許可を変更する権限（WRITE_DAC）がありません。\
             自分が所有するフォルダを使うか、フォルダの所有者にフル コントロールを付けてもらってください。\
             コマンドは実行していません。（{detail}）",
            path.display()
        )
    } else {
        anyhow!(
            "サンドボックスを準備できません: {} のアクセス許可を更新できませんでした。コマンドは実行していません。（{detail}）",
            path.display()
        )
    }
}

/// Makes `path` and everything below it writable for `sid`. Returns true when
/// the entry had to be added.
///
/// Only WRITE_DAC is needed, which a folder's owner always has. So folders that
/// grant the user just Modify (common on secondary drives) work, unlike the old
/// app's sandbox, which also needed WRITE_OWNER.
pub(super) fn grant_write(path: &Path, sid: *mut c_void) -> Result<bool> {
    let read = open(path, READ_CONTROL).with_context(|| {
        format!(
            "サンドボックスを準備できません: {} を開けません",
            path.display()
        )
    })?;
    if Dacl::read(&read, path)?.grants_write(sid) {
        return Ok(false);
    }
    let write = open(path, READ_CONTROL | WRITE_DAC).map_err(|error| {
        grant_error(
            path,
            error.raw_os_error().map(|code| code as u32),
            error.to_string(),
        )
    })?;
    Dacl::read(&write, path)?
        .update(&write, sid, SET_ACCESS, WRITE_MASK)
        .map_err(|code| grant_error(path, Some(code), format!("Win32 {code}")))?;
    Ok(true)
}

/// Removes the entries for `sid` that [`grant_write`] added.
pub(super) fn revoke(path: &Path, sid: *mut c_void) -> Result<()> {
    let file = open(path, READ_CONTROL | WRITE_DAC)
        .with_context(|| format!("open {} to remove the sandbox permission", path.display()))?;
    let dacl = Dacl::read(&file, path)?;
    // A null list has no entry to remove; writing an empty one would deny everyone.
    if dacl.acl.is_null() || !dacl.grants_write(sid) {
        return Ok(());
    }
    dacl.update(&file, sid, REVOKE_ACCESS, 0).map_err(|code| {
        anyhow!(
            "remove sandbox permission from {}: Win32 {code}",
            path.display()
        )
    })
}
