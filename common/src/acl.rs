//! The Windows access list of a file only this user may read.
use std::io::{Error, Result};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    AddAccessAllowedAce, GetLengthSid, GetTokenInformation, InitializeAcl, TokenUser, ACCESS_ALLOWED_ACE, ACL,
    ACL_REVISION, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Give the file at `path` an access list with one entry, full control for the user this process runs as, and nothing
/// inherited. The user is the SID in the process's own token, never a name to look up: Windows answers the name of a
/// user called like the computer with the computer's SID, and the name of a domain user with a local account's.
pub fn restrict(path: &Path) -> Result<()> {
    // Each holds its structure with the longest SID (68 bytes) after it, and u64 aligns both.
    let mut user = [0u64; 16];
    let mut list = [0u64; 16];
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: every buffer outlives the calls and is as large as they are told; `sid` points into `user`, and `wide`
    // is NUL-terminated.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(Error::last_os_error());
        }
        let (size, mut used) = (size_of_val(&user) as u32, 0);
        let read = match GetTokenInformation(token, TokenUser, user.as_mut_ptr().cast(), size, &mut used) {
            0 => Err(Error::last_os_error()),
            _ => Ok(()),
        };
        CloseHandle(token);
        read?;
        let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let acl = list.as_mut_ptr().cast::<ACL>();
        // the entry's last field, SidStart, is where the SID begins
        let len = (size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>()) as u32 + GetLengthSid(sid);
        if InitializeAcl(acl, len, ACL_REVISION) == 0
            || AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, sid) == 0
        {
            return Err(Error::last_os_error());
        }
        let what = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        match SetNamedSecurityInfoW(wide.as_ptr(), SE_FILE_OBJECT, what, null_mut(), null_mut(), acl, null()) {
            0 => Ok(()),
            code => Err(Error::from_raw_os_error(code as i32)),
        }
    }
}
