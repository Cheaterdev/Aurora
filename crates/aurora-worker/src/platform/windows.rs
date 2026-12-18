//! Windows: the worker folder under `%LOCALAPPDATA%` and the access list of
//! the key file. The only module of this crate with `unsafe`.

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW,
    NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
    TRUSTEE_IS_USER, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetLengthSid,
    GetSecurityDescriptorControl, GetTokenInformation, NO_INHERITANCE,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const ACCESS_ALLOWED: u8 = 0;
const ACCESS_DENIED: u8 = 1;
/// The string form of the SYSTEM account.
pub const SYSTEM_SID: &str = "S-1-5-18";

/// `%LOCALAPPDATA%\Aurora\worker`.
pub fn config_dir() -> Result<PathBuf, String> {
    match std::env::var_os("LOCALAPPDATA") {
        Some(dir) if !dir.is_empty() => Ok(PathBuf::from(dir).join("Aurora").join("worker")),
        _ => Err("LOCALAPPDATA is not set; give the worker file with --config".into()),
    }
}

/// Where tools are usually installed besides `PATH`: npm's global folder,
/// `~\.local\bin`, and `%LOCALAPPDATA%\Programs` with each program folder in
/// it (and its `bin` and `cmd`). `var` reads an environment variable. Only
/// folder listings; no file is opened.
pub fn install_dirs(var: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let base = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut dirs = Vec::new();
    if let Some(appdata) = base("APPDATA") {
        dirs.push(appdata.join("npm"));
    }
    if let Some(profile) = base("USERPROFILE") {
        dirs.push(profile.join(".local").join("bin"));
    }
    if let Some(local) = base("LOCALAPPDATA") {
        let programs = local.join("Programs");
        let mut inside: Vec<PathBuf> = std::fs::read_dir(&programs)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        inside.sort();
        dirs.push(programs);
        for dir in inside {
            dirs.push(dir.join("bin"));
            dirs.push(dir.join("cmd"));
            dirs.push(dir);
        }
    }
    dirs
}

pub fn machine_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "worker".into())
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Memory the system allocated with `LocalAlloc`, freed on drop.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a call documented to return
            // LocalAlloc memory and is freed once, here.
            unsafe { LocalFree(self.0) };
        }
    }
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: an open handle this module owns, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// A SID in a buffer aligned for it (a SID holds 32-bit sub-authorities).
struct Sid(Vec<u32>);

impl Sid {
    fn as_psid(&mut self) -> PSID {
        self.0.as_mut_ptr().cast()
    }
}

fn current_user_sid() -> io::Result<Sid> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the pseudo handle of this process and a valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Handle(token);
    let mut needed = 0_u32;
    // SAFETY: a size query: no buffer, a valid out pointer for the size.
    unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0_u64; (needed as usize).div_ceil(8)];
    // SAFETY: the buffer is at least `needed` bytes and 8-byte aligned.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call filled the buffer with a TOKEN_USER whose SID points
    // into the same buffer, which lives until the copy below is made.
    unsafe {
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let len = GetLengthSid(user.User.Sid) as usize;
        let mut sid = Sid(vec![0_u32; len.div_ceil(4)]);
        std::ptr::copy_nonoverlapping(user.User.Sid.cast::<u8>(), sid.as_psid().cast(), len);
        Ok(sid)
    }
}

fn system_sid() -> io::Result<Sid> {
    let mut size = SECURITY_MAX_SID_SIZE;
    let mut sid = Sid(vec![0_u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(4)]);
    // SAFETY: the buffer holds SECURITY_MAX_SID_SIZE bytes, as `size` says.
    let ok = unsafe { CreateWellKnownSid(WinLocalSystemSid, null_mut(), sid.as_psid(), &mut size) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid)
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text: *mut u16 = null_mut();
    // SAFETY: `sid` points to a valid SID; the string is LocalAlloc memory.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _free = Local(text.cast());
    // SAFETY: a NUL-terminated string the call just made.
    let units = unsafe {
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(text, len)
    };
    Ok(String::from_utf16_lossy(units))
}

/// The SID of the account this process runs as, like `S-1-5-21-...`.
pub fn current_user() -> io::Result<String> {
    sid_string(current_user_sid()?.as_psid())
}

/// Replaces the file's access list with full control for the current user
/// and SYSTEM only, and stops it inheriting entries from its folder.
pub fn restrict_to_owner(path: &Path) -> io::Result<()> {
    let mut user = current_user_sid()?;
    let mut system = system_sid()?;
    let entry = |sid: PSID, kind| EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_ALL_ACCESS,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: NO_INHERITANCE,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: kind,
            ptstrName: sid.cast(),
        },
    };
    let entries = [
        entry(user.as_psid(), TRUSTEE_IS_USER),
        entry(system.as_psid(), TRUSTEE_IS_WELL_KNOWN_GROUP),
    ];
    let mut acl: *mut ACL = null_mut();
    // SAFETY: two valid entries whose SIDs outlive the call; the new ACL is
    // LocalAlloc memory, freed by `Local`.
    let status = unsafe { SetEntriesInAclW(2, entries.as_ptr(), null(), &mut acl) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let acl = Local(acl.cast());
    let name = wide(path);
    // SAFETY: a NUL-terminated path and the ACL built above.
    let status = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl.0.cast(),
            null(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

/// One entry of a file's access list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessEntry {
    /// The account, like `S-1-5-18`; `type N` for an entry of another kind.
    pub sid: String,
    pub allowed: bool,
    pub mask: u32,
}

/// A file's access list, as the system reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAccess {
    /// Entries of the folder are not inherited.
    pub protected: bool,
    pub entries: Vec<AccessEntry>,
}

/// Reads the access list of `path`.
pub fn read_access(path: &Path) -> io::Result<FileAccess> {
    let name = wide(path);
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: a NUL-terminated path and valid out pointers; the descriptor
    // is LocalAlloc memory and `dacl` points into it.
    let status = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _free = Local(descriptor);
    let mut control = 0_u16;
    let mut revision = 0_u32;
    // SAFETY: the descriptor returned above.
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if dacl.is_null() {
        return Err(io::Error::other(
            "the file has no access list, so everyone may open it",
        ));
    }
    let mut size = ACL_SIZE_INFORMATION {
        AceCount: 0,
        AclBytesInUse: 0,
        AclBytesFree: 0,
    };
    // SAFETY: a valid ACL and a buffer of the size given.
    let ok = unsafe {
        GetAclInformation(
            dacl,
            (&raw mut size).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut entries = Vec::with_capacity(size.AceCount as usize);
    for index in 0..size.AceCount {
        let mut ace: *mut c_void = null_mut();
        // SAFETY: an index below the ACL's entry count.
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: every entry starts with an ACE_HEADER; allowed and denied
        // entries share the ACCESS_ALLOWED_ACE layout, the SID at SidStart.
        let entry = unsafe {
            let header = &*ace.cast::<ACE_HEADER>();
            match header.AceType {
                ACCESS_ALLOWED | ACCESS_DENIED => {
                    let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                    AccessEntry {
                        sid: sid_string((&raw mut (*ace).SidStart).cast())?,
                        allowed: header.AceType == ACCESS_ALLOWED,
                        mask: (*ace).Mask,
                    }
                }
                other => AccessEntry {
                    sid: format!("type {other}"),
                    allowed: false,
                    mask: 0,
                },
            }
        };
        entries.push(entry);
    }
    Ok(FileAccess {
        protected: control & SE_DACL_PROTECTED != 0,
        entries,
    })
}
