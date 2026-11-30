// Derived from OpenAI Codex, codex-rs/windows-sandbox-rs/src/token.rs
// (Apache-2.0, commit 065e18b04021008e2e7d504db8dc50275f589f73).
// Modified for Agent Desk Pi: reduced to the unelevated backend, owned handle
// and SID types, and an optional low integrity level. See THIRD_PARTY_NOTICES.md.

//! The restricted token a sandboxed command runs under.
//!
//! `WRITE_RESTRICTED` makes Windows check write access twice: once with the
//! user's normal rights and once with only the "restricting" SIDs below. A
//! write succeeds only if both pass, so a command can write only where an
//! access entry names one of those SIDs. Reads are checked once and are not
//! restricted.

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;

use anyhow::{Result, anyhow, ensure};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE, LUID, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, SetEntriesInAclW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
    TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACL, AdjustTokenPrivileges, CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, GetLengthSid,
    GetTokenInformation, LUA_TOKEN, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_PRIVILEGE_ENABLED, SID_AND_ATTRIBUTES, SetTokenInformation, TOKEN_ADJUST_DEFAULT,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL,
    TOKEN_DUPLICATE, TOKEN_GROUPS, TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY,
    TokenDefaultDacl, TokenGroups, TokenIntegrityLevel, WRITE_RESTRICTED,
};
use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use super::{LocalSid, last_error, to_wide};

const GENERIC_ALL: u32 = 0x1000_0000;
const SE_GROUP_LOGON_ID: u32 = 0xC000_0000;
const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;
const EVERYONE: &str = "S-1-1-0";
const OWNER_RIGHTS: &str = "S-1-3-4";
const LOW_INTEGRITY: &str = "S-1-16-4096";

/// Creates a primary token restricted to `capabilities`, the logon session and
/// Everyone.
///
/// Everyone and the logon SID are required: without them process start-up fails
/// (DLL initialization and CNG need objects that grant only those). The
/// consequence is that folders writable by Everyone stay writable. With
/// `low_integrity` (read-only mode), the mandatory integrity check blocks
/// writes to those too, because ordinary objects are medium integrity.
/// Workspace-write cannot use it: the writable folders would need a low
/// integrity label, which requires WRITE_OWNER (absent on folders that grant
/// only Modify; the old app failed that way).
pub(super) fn restricted_token(
    capabilities: &[LocalSid],
    low_integrity: bool,
) -> Result<OwnedHandle> {
    ensure!(!capabilities.is_empty(), "no capability SIDs provided");
    let base = process_token()?;
    let logon = logon_sid(&base)?;
    let everyone = LocalSid::parse(EVERYONE)?;

    let restricting: Vec<SID_AND_ATTRIBUTES> = capabilities
        .iter()
        .map(LocalSid::as_ptr)
        .chain([logon.as_ptr() as *mut c_void, everyone.as_ptr()])
        .map(|sid| SID_AND_ATTRIBUTES {
            Sid: sid,
            Attributes: 0,
        })
        .collect();

    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: `restricting` and the SIDs it points to outlive the call.
    let ok = unsafe {
        CreateRestrictedToken(
            base.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE | LUA_TOKEN | WRITE_RESTRICTED,
            0,
            ptr::null(),
            0,
            ptr::null(),
            restricting.len() as u32,
            restricting.as_ptr(),
            &mut token,
        )
    };
    if ok == 0 {
        return Err(last_error("CreateRestrictedToken"));
    }
    // SAFETY: CreateRestrictedToken returned a new handle that we own.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };

    set_default_dacl(&token, logon.as_ptr() as *mut c_void)?;
    enable_privilege(&token, "SeChangeNotifyPrivilege")?;
    if low_integrity {
        lower_integrity(&token)?;
    }
    Ok(token)
}

fn process_token() -> Result<OwnedHandle> {
    let access = TOKEN_DUPLICATE
        | TOKEN_QUERY
        | TOKEN_ASSIGN_PRIMARY
        | TOKEN_ADJUST_DEFAULT
        | TOKEN_ADJUST_SESSIONID
        | TOKEN_ADJUST_PRIVILEGES;
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the pseudo handle of the current process is always valid.
    if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) } == 0 {
        return Err(last_error("OpenProcessToken"));
    }
    // SAFETY: OpenProcessToken returned a new handle that we own.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

fn logon_sid(token: &OwnedHandle) -> Result<Vec<u8>> {
    let mut needed = 0;
    // SAFETY: a size query with an empty buffer.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenGroups,
            ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    ensure!(needed > 0, "invalid token group size");
    // u64 elements keep TOKEN_GROUPS and its pointers aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: the buffer holds `needed` bytes.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenGroups,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(last_error("GetTokenInformation(TokenGroups)"));
    }
    // SAFETY: on success Windows filled a TOKEN_GROUPS with `GroupCount`
    // entries whose SID pointers point into the same buffer.
    unsafe {
        let groups = buffer.as_ptr().cast::<TOKEN_GROUPS>();
        let first = ptr::addr_of!((*groups).Groups).cast::<SID_AND_ATTRIBUTES>();
        for index in 0..(*groups).GroupCount as usize {
            let group = &*first.add(index);
            if group.Attributes & SE_GROUP_LOGON_ID == SE_GROUP_LOGON_ID {
                let length = GetLengthSid(group.Sid) as usize;
                return Ok(std::slice::from_raw_parts(group.Sid.cast::<u8>(), length).to_vec());
            }
        }
    }
    Err(anyhow!(
        "このプロセスのトークンにログオン SID がないため、サンドボックスを作れません"
    ))
}

/// Keeps pipes and other objects the command creates within this logon session.
fn set_default_dacl(token: &OwnedHandle, logon: *mut c_void) -> Result<()> {
    let owner_rights = LocalSid::parse(OWNER_RIGHTS)?;
    // An OWNER RIGHTS entry replaces the owner's implicit WRITE_DAC, so another
    // process of the same user cannot rewrite these objects' permissions.
    let entries =
        [(logon, GENERIC_ALL), (owner_rights.as_ptr(), READ_CONTROL)].map(|(sid, access)| {
            EXPLICIT_ACCESS_W {
                grfAccessPermissions: access,
                grfAccessMode: GRANT_ACCESS,
                grfInheritance: 0,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: ptr::null_mut(),
                    MultipleTrusteeOperation: 0,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_UNKNOWN,
                    ptstrName: sid.cast(),
                },
            }
        });
    let mut dacl: *mut ACL = ptr::null_mut();
    // SAFETY: the entries and their SIDs outlive the call.
    let status = unsafe {
        SetEntriesInAclW(
            entries.len() as u32,
            entries.as_ptr(),
            ptr::null(),
            &mut dacl,
        )
    };
    ensure!(status == ERROR_SUCCESS, "SetEntriesInAclW failed: {status}");
    let info = TOKEN_DEFAULT_DACL { DefaultDacl: dacl };
    // SAFETY: `info` points to the ACL allocated above, freed after the call.
    let ok = unsafe {
        SetTokenInformation(
            token.as_raw_handle(),
            TokenDefaultDacl,
            ptr::from_ref(&info).cast(),
            size_of::<TOKEN_DEFAULT_DACL>() as u32,
        )
    };
    let result = if ok == 0 {
        Err(last_error("SetTokenInformation(TokenDefaultDacl)"))
    } else {
        Ok(())
    };
    // SAFETY: allocated by SetEntriesInAclW.
    unsafe { LocalFree(dacl.cast()) };
    result
}

/// Re-enables the one privilege DISABLE_MAX_PRIVILEGE must not remove: without
/// it, opening a path needs permission on every parent folder.
fn enable_privilege(token: &OwnedHandle, name: &str) -> Result<()> {
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: the name is NUL-terminated.
    if unsafe { LookupPrivilegeValueW(ptr::null(), to_wide(name).as_ptr(), &mut luid) } == 0 {
        return Err(last_error("LookupPrivilegeValueW"));
    }
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `privileges` holds one entry, matching PrivilegeCount.
    let ok = unsafe {
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &privileges,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_error("AdjustTokenPrivileges"));
    }
    // AdjustTokenPrivileges succeeds with ERROR_NOT_ALL_ASSIGNED.
    let status = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    ensure!(
        status == 0,
        "AdjustTokenPrivileges({name}) failed: {status}"
    );
    Ok(())
}

fn lower_integrity(token: &OwnedHandle) -> Result<()> {
    let low = LocalSid::parse(LOW_INTEGRITY)?;
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: low.as_ptr(),
            Attributes: SE_GROUP_INTEGRITY,
        },
    };
    // SAFETY: `label` points to a valid SID for the duration of the call.
    let ok = unsafe {
        let size = size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(low.as_ptr());
        SetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            ptr::from_ref(&label).cast(),
            size,
        )
    };
    if ok == 0 {
        return Err(last_error("SetTokenInformation(TokenIntegrityLevel)"));
    }
    Ok(())
}
