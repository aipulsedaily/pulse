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

/// TEST ONLY: run on the temp file right after it is created, before any
/// byte is written.
#[cfg(test)]
pub(crate) static TEST_AFTER_CREATE: parking_lot::Mutex<Option<(std::path::PathBuf, CreateHook)>> = parking_lot::Mutex::new(None);

/// TEST ONLY: writes to these paths fail (a full disk, a lost rename) —
/// keyed by path so parallel tests never fail each other's writes.
#[cfg(test)]
pub(crate) static TEST_FAIL_WRITES: parking_lot::Mutex<Option<std::collections::HashSet<std::path::PathBuf>>> = parking_lot::Mutex::new(None);

#[cfg(test)]
pub(crate) fn test_fail_writes(path: &Path, fail: bool) {
    let mut g = TEST_FAIL_WRITES.lock();
    let set = g.get_or_insert_with(Default::default);
    if fail {
        set.insert(path.to_path_buf());
    } else {
        set.remove(path);
    }
}

/// TEST ONLY: what `TEST_AFTER_CREATE` runs on the just-created file.
#[cfg(test)]
pub(crate) type CreateHook = Box<dyn FnOnce(&std::fs::File) + Send>;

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
    #[cfg(test)]
    if TEST_FAIL_WRITES.lock().as_ref().is_some_and(|s| s.contains(path)) {
        return Err(std::io::Error::other("test: injected write failure"));
    }
    // G7: a temp name of its own for every write (never a leftover, never
    // a concurrent writer's, never one pending deletion).
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".{}.{n}.tmp", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    // G7: a secret file is PRIVATE FROM CREATION — created with its
    // protected owner-only security descriptor and no sharing, so no other
    // account can ever hold a handle to it.
    let mut f = if private { create_private(&tmp)? } else { std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)? };
    step("create");
    #[cfg(test)]
    {
        let hook = {
            let mut g = TEST_AFTER_CREATE.lock();
            if g.as_ref().is_some_and(|(p, _)| p == path) { g.take() } else { None }
        };
        if let Some((_, hook)) = hook {
            hook(&f);
        }
    }
    let res = (|| {
        if private {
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
    // A rename that fails leaves no copy behind (it may hold a secret).
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    step("rename");
    Ok(())
}

/// The writer pid a `write_durable` temp name carries (`<name>.<pid>.<n>.tmp`),
/// if `name` is one (pure).
pub(crate) fn temp_writer_pid(name: &str) -> Option<u32> {
    let stem = name.strip_suffix(".tmp")?;
    let mut parts = stem.rsplitn(3, '.');
    let n = parts.next()?;
    let pid = parts.next()?;
    let _base = parts.next()?;
    (n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty()).then_some(())?;
    pid.parse().ok()
}

/// L: delete crash-leftover temp copies (`<name>.<pid>.<n>.tmp` — possibly
/// holding secrets) in `dirs` whose writer is not this process. Returns how
/// many were removed.
pub(crate) fn sweep_leftover_temps(dirs: &[std::path::PathBuf]) -> u32 {
    let me = std::process::id();
    let mut n = 0;
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if temp_writer_pid(&name).is_some_and(|pid| pid != me) && e.path().is_file() && std::fs::remove_file(e.path()).is_ok() {
                n += 1;
            }
        }
    }
    n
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

/// Create `path` (it must not exist) with a protected DACL — the current
/// user and SYSTEM only, nothing inherited — and no sharing at all.
#[cfg(windows)]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle as _;
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{LocalFree, GENERIC_WRITE, HLOCAL};
    use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::{CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_MODE};
    let sid = current_user_sid()?;
    let sddl = HSTRING::from(format!("D:P(A;;FA;;;SY)(A;;FA;;;{sid})"));
    let err = |e: windows::core::Error| std::io::Error::other(e.to_string());
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None).map_err(err)?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let h = CreateFileW(
            &HSTRING::from(path.as_os_str()),
            GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            Some(&sa),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        );
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        let h = h.map_err(err)?;
        Ok(std::fs::File::from_raw_handle(h.0))
    }
}

#[cfg(not(windows))]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// TEST ONLY: an open file's DACL as SDDL (through its own handle — a
/// private file shares nothing, so it cannot be opened by name meanwhile).
#[cfg(all(test, windows))]
pub(crate) fn dacl_sddl_of(f: &std::fs::File) -> std::io::Result<String> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::{LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let rc = GetSecurityInfo(HANDLE(f.as_raw_handle()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, None, None, Some(&mut sd));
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

/// TEST ONLY: who a DACL grants — every ACE's (type, trustee SID) with the
/// SID in its full `S-1-…` form, read from the ACL itself. Never the SDDL
/// text: SDDL abbreviates well-known accounts (`LA` is the built-in
/// Administrator, `BA`, `SY`, …), so a text compare against the token's SID
/// string fails for exactly those users (CI runs as the built-in
/// Administrator). An ACE whose layout is not the basic allowed/denied one
/// is reported with an empty SID (never matches a trustee).
#[cfg(all(test, windows))]
unsafe fn ace_trustees(dacl: *const windows::Win32::Security::ACL) -> std::io::Result<Vec<(u8, String)>> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{AclSizeInformation, GetAce, GetAclInformation, ACE_HEADER, ACL_SIZE_INFORMATION, PSID};
    let err = |e: windows::core::Error| std::io::Error::other(e.to_string());
    if dacl.is_null() {
        return Err(std::io::Error::other("no DACL (everyone has access)"));
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    GetAclInformation(dacl, (&mut info as *mut ACL_SIZE_INFORMATION).cast(), std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32, AclSizeInformation).map_err(err)?;
    let mut out = Vec::new();
    for i in 0..info.AceCount {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        GetAce(dacl, i, &mut ace).map_err(err)?;
        let kind = (*(ace as *const ACE_HEADER)).AceType;
        // ACCESS_ALLOWED_ACE (0) and ACCESS_DENIED_ACE (1): header, mask, SID.
        if kind > 1 {
            out.push((kind, String::new()));
            continue;
        }
        let sid = PSID(ace.cast::<u8>().add(std::mem::size_of::<ACE_HEADER>() + 4).cast());
        let mut s = windows::core::PWSTR::null();
        ConvertSidToStringSidW(sid, &mut s).map_err(err)?;
        let text = s.to_string().map_err(|e| std::io::Error::other(e.to_string()));
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        out.push((kind, text?));
    }
    Ok(out)
}

/// TEST ONLY: `path`'s DACL trustees (see `ace_trustees`).
#[cfg(all(test, windows))]
pub(crate) fn dacl_trustees(path: &Path) -> std::io::Result<Vec<(u8, String)>> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let rc = GetNamedSecurityInfoW(&HSTRING::from(path.as_os_str()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut dacl), None, &mut sd);
        if rc.0 != 0 {
            return Err(std::io::Error::from_raw_os_error(rc.0 as i32));
        }
        let out = ace_trustees(dacl);
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        out
    }
}

/// TEST ONLY: an open file's DACL trustees (see `ace_trustees`).
#[cfg(all(test, windows))]
pub(crate) fn dacl_trustees_of(f: &std::fs::File) -> std::io::Result<Vec<(u8, String)>> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::{LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let rc = GetSecurityInfo(HANDLE(f.as_raw_handle()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut dacl), None, Some(&mut sd));
        if rc.0 != 0 {
            return Err(std::io::Error::from_raw_os_error(rc.0 as i32));
        }
        let out = ace_trustees(dacl);
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        out
    }
}

/// TEST ONLY: the owner-only rule on a DACL's trustees — at least one ACE,
/// every ACE an ALLOW for SYSTEM (`S-1-5-18`) or for `me` (the token user's
/// full SID), compared as SIDs. Err names the offending ACE.
#[cfg(all(test, windows))]
pub(crate) fn owner_only(trustees: &[(u8, String)], me: &str) -> Result<(), String> {
    if trustees.is_empty() {
        return Err("no ACE at all".into());
    }
    for (kind, sid) in trustees {
        if *kind != 0 || (sid != "S-1-5-18" && sid != me) {
            return Err(format!("an ACE (type {kind}) for {sid:?}; allowed: S-1-5-18 and {me}"));
        }
    }
    Ok(())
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
        // A leftover temp file (a crash mid-write) is never written to.
        let tmp = p.with_file_name("order.json.tmp");
        std::fs::write(&tmp, b"stale").expect("tmp");
        write_durable(&p, b"{\"b\":2}", true).expect("write");
        assert_eq!(std::fs::read(&tmp).expect("left alone"), b"stale");
        assert_eq!(std::fs::read(&p).expect("read"), b"{\"b\":2}");
        let _ = std::fs::remove_file(&tmp);
    }

    /// L: an earlier run's leftover temp copies are swept; this run's are
    /// kept; other files are untouched.
    #[test]
    fn leftover_temp_copies_of_an_earlier_run_are_swept() {
        let d = dir().join("sweep");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let me = std::process::id();
        let other = if me == 4 { 8 } else { 4 };
        for n in [format!("holder-secrets.json.{other}.3.tmp"), format!("x.remote.json.{me}.1.tmp"), "state.json".into(), "a.json.tmp".into()] {
            std::fs::write(d.join(&n), b"s").unwrap();
        }
        assert_eq!(sweep_leftover_temps(std::slice::from_ref(&d)), 1);
        let mut left: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, vec!["a.json.tmp".to_string(), "state.json".into(), format!("x.remote.json.{me}.1.tmp")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A write whose final rename fails leaves no temp copy behind (it may
    /// hold a secret).
    #[test]
    fn a_failed_rename_leaves_no_temp_copy() {
        let d = dir().join("rename-fails");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("dir");
        // The target is a non-empty directory: the rename cannot replace it.
        let p = d.join("store.json");
        std::fs::create_dir_all(p.join("x")).expect("blocking dir");
        assert!(write_durable(&p, b"secret", true).is_err(), "premise: the rename failed");
        let left: Vec<_> = std::fs::read_dir(&d).expect("list").flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().ends_with(".tmp")).collect();
        assert!(left.is_empty(), "temp copies left behind: {left:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// G7: a secrets file is private FROM CREATION — its DACL, read right
    /// after the create and before any byte is written, is already the
    /// protected owner-only one (no window for another account's handle).
    #[cfg(windows)]
    #[test]
    fn a_secret_file_is_private_from_its_creation() {
        let p = dir().join("born-private.json");
        let seen = std::sync::Arc::new(parking_lot::Mutex::new((String::new(), Vec::new())));
        let s2 = seen.clone();
        *TEST_AFTER_CREATE.lock() = Some((
            p.clone(),
            Box::new(move |f: &std::fs::File| {
                *s2.lock() = (
                    dacl_sddl_of(f).unwrap_or_else(|e| format!("unreadable: {e}")),
                    dacl_trustees_of(f).unwrap_or_default(),
                );
            }),
        ));
        write_durable(&p, b"{}", true).expect("write");
        let (sddl, who) = seen.lock().clone();
        let me = current_user_sid().expect("sid");
        assert!(sddl.starts_with("D:P"), "protected at creation: {sddl:?}");
        assert_eq!(owner_only(&who, &me), Ok(()), "at creation: {sddl} {who:?}");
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
        // Compared as SIDs (the built-in Administrator is `LA` in SDDL).
        let who = dacl_trustees(&p).expect("trustees");
        assert_eq!(owner_only(&who, &me), Ok(()), "a secrets file: {sddl} {who:?}");
        assert!(who.iter().any(|(_, s)| *s == me), "premise: the user's own ACE is read as its SID: {who:?}");
        // The control: a non-secret store keeps the directory's ACL.
        let q = dir().join("plain.json");
        write_durable(&q, b"{}", false).expect("write");
        assert!(!dacl_sddl(&q).expect("dacl").starts_with("D:P"), "control: plain stores inherit");
        // The check itself: an ACE for anyone else, or a deny, is caught.
        assert!(owner_only(&[(0, "S-1-5-18".into()), (0, "S-1-1-0".into())], &me).is_err(), "control: Everyone is caught");
        assert!(owner_only(&[(1, me.clone())], &me).is_err(), "control: a deny is caught");
        assert!(owner_only(&[], &me).is_err(), "control: an empty DACL is caught");
    }

    /// CI fix: a user who IS the built-in Administrator (SDDL abbreviates
    /// that account to `LA`) is recognized by SID — the abbreviated SDDL a
    /// text compare stumbled on, converted by Windows itself.
    #[cfg(windows)]
    #[test]
    fn an_abbreviated_trustee_is_compared_as_its_sid() {
        use windows::core::HSTRING;
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
        use windows::Win32::Security::{GetSecurityDescriptorDacl, ACL, PSECURITY_DESCRIPTOR};
        use windows::core::BOOL;
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from("D:P(A;;FA;;;SY)(A;;FA;;;LA)"), SDDL_REVISION_1, &mut sd, None).expect("sddl");
            let (mut present, mut defaulted) = (BOOL(0), BOOL(0));
            let mut dacl: *mut ACL = std::ptr::null_mut();
            GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted).expect("dacl");
            let who = ace_trustees(dacl).expect("trustees");
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            assert_eq!(who.len(), 2, "{who:?}");
            assert_eq!(who[0], (0, "S-1-5-18".to_string()));
            let la = &who[1].1;
            assert!(la.starts_with("S-1-5-21-") && la.ends_with("-500"), "LA is this machine's built-in Administrator: {la}");
            assert_eq!(owner_only(&who, la), Ok(()), "a built-in Administrator user is the owner");
            assert!(owner_only(&who, "S-1-5-21-1-2-3-1001").is_err(), "control: another user is not");
        }
    }
}
