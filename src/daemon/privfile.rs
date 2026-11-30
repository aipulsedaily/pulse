//! Durable (and, for secrets, owner-only) writes of the daemon's small
//! local stores: the remote checkpoints, the kept holder secrets, the host
//! cache, the consent answers, the kill queue.
//!
//! Durable: a power cut — the very event remote persistence exists for —
//! must never leave a store empty or truncated. The bytes go to a fresh
//! temp file, are `sync_all`ed, and only then renamed over the old file
//! (NTFS journals the rename; the data was flushed before it).
//!
//! Private: a file holding holder secrets (the key to a held, often root,
//! shell) is created with an explicit PROTECTED DACL granting the current
//! user and SYSTEM only — whatever the directory (a `TC_DATA_DIR`, say)
//! would have let it inherit. The DACL is set while the file is still
//! empty, before any secret byte is written.

use std::io::Write as _;
use std::path::Path;

#[cfg(test)]
thread_local! {
    /// The steps of the last writes on this thread, in order (tests prove
    /// the order: owner-only before the first byte, sync before rename).
    pub(crate) static STEPS: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn step(_s: &'static str) {
    #[cfg(test)]
    STEPS.with(|v| v.borrow_mut().push(_s));
}

/// Write `data` to `path` durably; `private` = owner-only (secrets).
pub(crate) fn write_durable(path: &Path, data: &[u8], private: bool) -> std::io::Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    // A leftover from a crash may carry another ACL: never reuse it.
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    step("create");
    let res = (|| {
        if private {
            owner_only(&tmp)?;
            step("owner-only");
        }
        f.write_all(data)?;
        step("write");
        f.sync_all()?;
        step("sync");
        Ok(())
    })();
    drop(f);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)?;
    step("rename");
    Ok(())
}

/// The current user's SID, as a string (`S-1-5-21-…`).
#[cfg(windows)]
pub(crate) fn current_user_sid() -> std::io::Result<String> {
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let err = |e: windows::core::Error| std::io::Error::other(e.to_string());
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(err)?;
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        let mut buf = vec![0u8; len.max(1) as usize];
        let got = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len);
        let _ = CloseHandle(token);
        got.map_err(err)?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s = windows::core::PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut s).map_err(err)?;
        let out = s.to_string().map_err(|e| std::io::Error::other(e.to_string()));
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        out
    }
}

/// Replace `path`'s DACL with a protected one: the current user and
/// SYSTEM, full control; nobody else, nothing inherited.
#[cfg(windows)]
fn owner_only(path: &Path) -> std::io::Result<()> {
    use windows::core::{BOOL, HSTRING};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    let sid = current_user_sid()?;
    let sddl = HSTRING::from(format!("D:P(A;;FA;;;SY)(A;;FA;;;{sid})"));
    let err = |e: windows::core::Error| std::io::Error::other(e.to_string());
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None).map_err(err)?;
        let mut present = BOOL::default();
        let mut defaulted = BOOL::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let got = GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted);
        let rc = if got.is_ok() {
            SetNamedSecurityInfoW(
                &HSTRING::from(path.as_os_str()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl as *const ACL),
                None,
            )
        } else {
            windows::Win32::Foundation::WIN32_ERROR(1)
        };
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        got.map_err(err)?;
        if rc.0 != 0 {
            return Err(std::io::Error::from_raw_os_error(rc.0 as i32));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn owner_only(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// TEST/diagnostic: `path`'s DACL as SDDL (`D:P(A;;FA;;;SY)…`).
#[cfg(all(test, windows))]
pub(crate) fn dacl_sddl(path: &Path) -> std::io::Result<String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let rc = GetNamedSecurityInfoW(
            &HSTRING::from(path.as_os_str()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            &mut sd,
        );
        if rc.0 != 0 {
            return Err(std::io::Error::from_raw_os_error(rc.0 as i32));
        }
        let mut s = windows::core::PWSTR::null();
        let conv = ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut s, None);
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        conv.map_err(|e| std::io::Error::other(e.to_string()))?;
        let out = s.to_string().map_err(|e| std::io::Error::other(e.to_string()));
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("pulse-privfile-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    /// D11: every store write reaches the disk BEFORE it replaces the old
    /// file (a power cut can never leave an empty store), and a secret
    /// file is owner-only before its first byte.
    #[test]
    fn a_store_write_syncs_before_it_replaces_and_secrets_are_closed_first() {
        let p = dir().join("order.json");
        for private in [false, true] {
            STEPS.with(|v| v.borrow_mut().clear());
            write_durable(&p, b"{\"a\":1}", private).expect("write");
            let steps = STEPS.with(|v| v.borrow().clone());
            let at = |s: &str| steps.iter().position(|x| *x == s);
            assert!(at("sync").is_some_and(|s| at("rename").is_some_and(|r| s < r)), "sync before rename: {steps:?}");
            assert!(at("write").is_some_and(|w| at("sync").is_some_and(|s| w < s)), "{steps:?}");
            if private {
                assert!(at("owner-only").is_some_and(|o| at("write").is_some_and(|w| o < w)), "closed before the first byte: {steps:?}");
            }
            assert_eq!(std::fs::read(&p).expect("read"), b"{\"a\":1}");
        }
        // A leftover temp file (a crash mid-write) is never reused.
        let tmp = p.with_file_name("order.json.tmp");
        std::fs::write(&tmp, b"stale").expect("tmp");
        write_durable(&p, b"{\"b\":2}", true).expect("write");
        assert!(!tmp.exists());
        assert_eq!(std::fs::read(&p).expect("read"), b"{\"b\":2}");
    }

    /// D11: a secrets file grants the current user and SYSTEM only — no
    /// Everyone, Users, Authenticated Users or any other account — and
    /// inherits nothing from its directory.
    #[cfg(windows)]
    #[test]
    fn a_secret_file_is_owner_only() {
        let p = dir().join("secrets.json");
        write_durable(&p, b"{}", true).expect("write");
        let sddl = dacl_sddl(&p).expect("dacl");
        let me = current_user_sid().expect("sid");
        assert!(sddl.starts_with("D:P"), "the DACL is protected (nothing inherited): {sddl}");
        let aces: Vec<&str> = sddl.split('(').skip(1).map(|a| a.trim_end_matches(')')).collect();
        assert!(!aces.is_empty(), "{sddl}");
        for ace in aces {
            let who = ace.rsplit(';').next().unwrap_or("");
            assert!(who == "SY" || who == me, "an ACE for {who} on a secrets file: {sddl}");
        }
        // The control: a non-secret store keeps the directory's ACL.
        let q = dir().join("plain.json");
        write_durable(&q, b"{}", false).expect("write");
        assert!(!dacl_sddl(&q).expect("dacl").starts_with("D:P"), "control: plain stores inherit");
    }
}
