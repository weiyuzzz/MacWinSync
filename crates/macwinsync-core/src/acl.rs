//! Restrict a file so only the current user can read it (Phase 2,
//! Issue #5: the identity private key and the clipboard history used
//! to be world-readable on Windows, where there is no Unix mode bit).
//!
//! Unix already gets 0600 through `Store::atomic_write_mode`, which
//! applies the mode to the temp file *before* the rename — the
//! restriction below is the Windows half of the same guarantee, and
//! it is applied to the temp file before any secret bytes are
//! written, for the same reason: the rename preserves the file's own
//! security descriptor, so the destination inherits the restriction.
//!
//! On Windows the DACL is replaced with a single entry granting the
//! current user full control, and the DACL is marked protected so no
//! ACE is inherited from the parent directory (%APPDATA% hands out
//! broad inherited ACEs, which is exactly the hole being closed).
//! A failure is an error, never a silent no-op — the caller logs it
//! loudly and keeps the write, because losing the identity key or the
//! history over an ACL quirk (e.g. a data dir on a FAT32 volume,
//! which has no ACLs at all) would be worse than a loose ACL.

use crate::Result;
use std::path::Path;

/// Restrict `path` to the current user: 0600 on Unix, a
/// current-user-only protected DACL on Windows. Other platforms are
/// a no-op (the app only ships on macOS/Windows/Linux).
pub fn restrict_to_current_user(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        restrict_windows(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(windows)]
fn restrict_windows(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::core::{PCWSTR, PWSTR};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_SUCCESS, GENERIC_ALL, HANDLE, HLOCAL,
    };
    use windows_sys::Win32::Security::Authorization::{
        SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE,
        SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSID, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// RAII for the process-token handle: every error return below
    /// must close it, and a guard is cheaper to audit than six
    /// `CloseHandle` call sites.
    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    /// RAII for the ACL built by `SetEntriesInAclW`: it is heap
    /// memory owned by the caller until `SetNamedSecurityInfoW`
    /// copies it into the file's security descriptor.
    struct AclGuard(*mut ACL);
    impl Drop for AclGuard {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0 as HLOCAL) };
        }
    }

    unsafe {
        // The current user's SID, from the process token.
        let mut raw_token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) == 0 {
            return Err(crate::err(format!(
                "OpenProcessToken failed: Win32 error {}",
                GetLastError()
            )));
        }
        let _token = TokenGuard(raw_token);
        let mut len: u32 = 0;
        // First call with a zero-length buffer: fails, but reports
        // the size needed.
        let _ = GetTokenInformation(raw_token, TokenUser, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            return Err(crate::err(format!(
                "GetTokenInformation (size probe) failed: Win32 error {}",
                GetLastError()
            )));
        }
        let mut buf = vec![0u8; len as usize];
        if GetTokenInformation(
            raw_token,
            TokenUser,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            len,
            &mut len,
        ) == 0
        {
            return Err(crate::err(format!(
                "GetTokenInformation failed: Win32 error {}",
                GetLastError()
            )));
        }
        let sid: PSID = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;

        // One ACE: the current user, full control, no inheritance.
        let explicit = EXPLICIT_ACCESS_W {
            grfAccessPermissions: GENERIC_ALL,
            grfAccessMode: SET_ACCESS,
            grfInheritance: windows_sys::Win32::Security::NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: sid as PWSTR,
            },
        };
        let mut new_acl: *mut ACL = std::ptr::null_mut();
        let rc = SetEntriesInAclW(1, &explicit, std::ptr::null(), &mut new_acl);
        if rc != ERROR_SUCCESS {
            return Err(crate::err(format!(
                "SetEntriesInAclW failed: Win32 error {rc}"
            )));
        }
        let _acl = AclGuard(new_acl);

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let rc = SetNamedSecurityInfoW(
            wide.as_ptr() as PCWSTR,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_acl,
            std::ptr::null(),
        );
        if rc != ERROR_SUCCESS {
            return Err(crate::err(format!(
                "SetNamedSecurityInfoW failed for {}: Win32 error {rc}",
                path.display()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn restrict_sets_0600_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        std::fs::write(&path, b"secret").unwrap();
        // Start loose: the restriction must tighten it.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        restrict_to_current_user(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn restrict_missing_file_errors() {
        // A failed restriction must be an error the caller can log
        // loudly — never a silent success.
        let dir = tempfile::tempdir().unwrap();
        let err = restrict_to_current_user(&dir.path().join("does-not-exist")).unwrap_err();
        assert!(!err.0.is_empty());
    }
}
