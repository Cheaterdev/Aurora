//! Windows specifics: network drives and UNC shares.

use std::path::{Component, Path, Prefix};

use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

// windows-sys only exposes this under another feature; the value is fixed by the Win32 API.
const DRIVE_REMOTE: u32 = 4;

// Client configuration files live in the Windows user's profile and inherit its ACL.
pub fn private_file_mode(_options: &mut std::fs::OpenOptions) {}

/// Flushes a folder by opening it with backup semantics and flushing the
/// handle. Some volumes refuse a folder handle with write access (and NTFS
/// journals the rename itself), so that refusal is not an error.
pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const SHARE_ALL: u32 = 0x7;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let opened = std::fs::OpenOptions::new()
        .access_mode(GENERIC_WRITE)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir);
    match opened {
        Ok(handle) => match handle.sync_all() {
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
            other => other,
        },
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(err) => Err(err),
    }
}

/// Why `path` (already absolute) is on a network location, if it is.
pub fn network_location(path: &Path) -> Option<String> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => {
            Some("it is on a network share (UNC path)".to_owned())
        }
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            let root: Vec<u16> = [letter as u16, b':' as u16, b'\\' as u16, 0].to_vec();
            // SAFETY: `root` is a NUL-terminated UTF-16 string that outlives the call.
            let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
            (kind == DRIVE_REMOTE)
                .then(|| format!("drive {}: is a network drive", char::from(letter)))
        }
        _ => None,
    }
}
