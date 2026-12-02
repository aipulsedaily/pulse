//! Thin libc wrappers and the `~/.pulse` path/security rules.

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

pub fn errno() -> io::Error {
    io::Error::last_os_error()
}

/// The runtime root (`~/.pulse` lives under it). G6: Pulse's wrapper
/// resolves `$HOME` ONCE to its physical path, validates it, and passes it
/// as `PULSE_HOME` — every holder operation (attach, ls, kill, screen, gc,
/// re-exec) uses that, never the logical `$HOME`, whose symlinks someone
/// may re-point meanwhile. It must be physical: absolute and its own
/// canonical path. (No `PULSE_HOME`: an older wrapper — `$HOME`.)
pub fn home() -> io::Result<PathBuf> {
    if let Some(p) = std::env::var_os("PULSE_HOME").filter(|h| !h.is_empty()) {
        let p = PathBuf::from(p);
        let canon = std::fs::canonicalize(&p)?;
        if !p.is_absolute() || canon != p {
            return Err(io::Error::other(format!("PULSE_HOME {} is not a physical path", p.display())));
        }
        return Ok(p);
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("HOME is not set"))
}

pub fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

/// Create (0700) or validate one private directory. Refused — never widened
/// or "repaired" — when it is a symlink, not ours, or group/other
/// accessible: someone else may have pre-created it.
pub fn private_dir(p: &Path) -> io::Result<()> {
    let _ = std::fs::DirBuilder::new().mode(0o700).create(p);
    let md = std::fs::symlink_metadata(p)?;
    if !md.file_type().is_dir() || md.uid() != euid() || md.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "refusing unsafe directory {} (uid {} mode {:o})",
            p.display(),
            md.uid(),
            md.mode() & 0o7777
        )));
    }
    Ok(())
}

/// `~/.pulse`, validated.
pub fn pulse_dir() -> io::Result<PathBuf> {
    let p = home()?.join(".pulse");
    private_dir(&p)?;
    Ok(p)
}

/// This machine's identity (`/etc/machine-id`, else the D-Bus copy, else
/// the hostname), 16 hex chars: the run directory is per MACHINE, so a home
/// shared over NFS by several servers never mixes their sockets, pids and
/// sidecars (host B's gc must not unlink host A's live sessions).
pub fn machine_key() -> String {
    for f in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(s) = std::fs::read_to_string(f) {
            let s = s.trim();
            if s.len() >= 16 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return s[..16].to_ascii_lowercase();
            }
        }
    }
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    pulse_hold::sha256_hex(host.trim().as_bytes())[..16].to_string()
}

/// The current boot (a sidecar from an earlier boot names pids that may
/// now belong to anything). M6: None when it cannot be read — an unknown
/// boot is never "another boot".
pub fn boot_id() -> Option<String> {
    #[cfg(test)]
    if let Some(b) = TEST_BOOT.with(|t| t.borrow().clone()) {
        return b;
    }
    boot_id_from(std::fs::read_to_string("/proc/sys/kernel/random/boot_id"))
}

/// (pure) the boot id a read of `boot_id` gave: None on any failure or an
/// empty file.
pub fn boot_id_from(r: io::Result<String>) -> Option<String> {
    r.ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: this thread's boot id read (Some(None): unreadable).
    pub static TEST_BOOT: std::cell::RefCell<Option<Option<String>>> = const { std::cell::RefCell::new(None) };
}

/// `~/.pulse/run`, validated: the parent of every machine's run dir.
pub fn run_root() -> io::Result<PathBuf> {
    let p = pulse_dir()?.join("run");
    private_dir(&p)?;
    Ok(p)
}

/// `~/.pulse/run/<machine>`, validated: sockets, sidecars, logs, agent links.
pub fn run_dir() -> io::Result<PathBuf> {
    let p = run_root()?.join(machine_key());
    private_dir(&p)?;
    Ok(p)
}

/// `~/.pulse/rt`: the content-addressed binaries.
pub fn rt_dir() -> io::Result<PathBuf> {
    let p = pulse_dir()?.join("rt");
    private_dir(&p)?;
    Ok(p)
}

/// Session ids are Pulse terminal UUIDs; anything else is refused before it
/// can name a path.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

pub fn peer_uid(s: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    (r == 0).then_some(cred.uid)
}

pub fn set_nonblocking(fd: RawFd, on: bool) -> io::Result<()> {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl < 0 {
            return Err(errno());
        }
        let nfl = if on { fl | libc::O_NONBLOCK } else { fl & !libc::O_NONBLOCK };
        if libc::fcntl(fd, libc::F_SETFL, nfl) < 0 {
            return Err(errno());
        }
    }
    Ok(())
}

pub fn set_cloexec(fd: RawFd) {
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
}

/// M6: is process `pid` PROVEN gone? Only `kill(pid, 0)` failing with
/// ESRCH proves it. EPERM is a live process of another user; a pid of 0 or
/// below names no single process (a default sidecar) — neither is "gone".
pub fn proven_gone(pid: i64) -> bool {
    if pid <= 0 || pid > i32::MAX as i64 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    gone_from(rc, io::Error::last_os_error().raw_os_error().unwrap_or(0))
}

/// (pure) what one `kill(pid, 0)` result proves: gone only on ESRCH.
pub fn gone_from(rc: i32, err: i32) -> bool {
    rc == -1 && err == libc::ESRCH
}

pub fn set_winsize(fd: RawFd, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
    }
}

pub fn get_winsize(fd: RawFd) -> Option<(u16, u16)> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    (r == 0 && ws.ws_col > 0 && ws.ws_row > 0).then_some((ws.ws_col, ws.ws_row))
}

/// Read 32 random bytes from the kernel.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    let mut filled = 0;
    while filled < N {
        let r = unsafe {
            libc::getrandom(b[filled..].as_mut_ptr() as *mut libc::c_void, N - filled, 0)
        };
        if r > 0 {
            filled += r as usize;
        } else if errno().kind() != io::ErrorKind::Interrupted {
            // No getrandom (ancient kernel): fall back to /dev/urandom.
            if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
                use std::io::Read;
                let _ = f.read_exact(&mut b);
            }
            break;
        }
    }
    b
}

/// Constant-time equality (secret checks).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b) {
        d |= x ^ y;
    }
    d == 0
}

pub fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

/// Write all of `buf` to a (blocking) fd.
pub fn write_all_fd(fd: RawFd, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let r = unsafe { libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
        if r < 0 {
            let e = errno();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        buf = &buf[r as usize..];
    }
    Ok(())
}

/// The 12-hex directory name a sidecar's `build` names — None unless the
/// sidecar names a FULL build identity: exactly 64 hex digits, the identity
/// `verified_build` requires (R10, Astra 9: twelve leading hex digits
/// followed by anything else named a directory for a build no holder can
/// have reported; a corrupt or hostile sidecar must never be sliced inside
/// a UTF-8 character or turned into a path either).
pub fn build_dir_name(build: &str) -> Option<&str> {
    (build.len() == 64 && build.bytes().all(|b| b.is_ascii_hexdigit())).then(|| &build[..12])
}

/// A build name for messages: its leading hex digits only (≤ 12).
pub fn build_label(build: &str) -> String {
    build.chars().take_while(char::is_ascii_hexdigit).take(12).collect()
}

/// The installed binary of build `sha` (`~/.pulse/rt/<sha12>/pulse-hold`),
/// returned only when every component is ours and private, it is a regular
/// file nobody else can write, and its bytes hash to exactly `sha`. This is
/// what a version-skewed attach re-execs (never `/proc/<pid>/exe`: a
/// non-dumpable holder's exe link is unreadable to its own user).
pub fn verified_build(sha: &str) -> Option<PathBuf> {
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let dir = rt_dir().ok()?.join(&sha[..12]);
    let md = std::fs::symlink_metadata(&dir).ok()?;
    if !md.file_type().is_dir() || md.uid() != euid() || md.mode() & 0o022 != 0 {
        return None;
    }
    let bin = dir.join("pulse-hold");
    let md = std::fs::symlink_metadata(&bin).ok()?;
    if !md.file_type().is_file() || md.uid() != euid() || md.mode() & 0o022 != 0 {
        return None;
    }
    let bytes = std::fs::read(&bin).ok()?;
    (pulse_hold::sha256_hex(&bytes) == sha).then_some(bin)
}

/// Close every fd at or above `from` except `keep` (all of them — not just
/// the first 4096: a host with a huge RLIMIT_NOFILE can hand us fds above
/// that, and one left open pins sshd's pipe or pty).
pub fn close_fds_from(from: i32, keep: &[i32]) {
    let fds: Vec<i32> = match std::fs::read_dir("/proc/self/fd") {
        Ok(rd) => rd
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .collect(),
        Err(_) => (from..4096).collect(),
    };
    for fd in fds {
        if fd >= from && !keep.contains(&fd) {
            unsafe { libc::close(fd) };
        }
    }
}

/// The running executable's bytes (`/proc/self/exe`), for self-check and the
/// build hash reported in `hattach`.
pub fn self_sha() -> String {
    std::fs::read("/proc/self/exe")
        .map(|b| pulse_hold::sha256_hex(&b))
        .unwrap_or_default()
}

/// The lock file in every content-addressed build directory
/// (`~/.pulse/rt/<h12>/.lock`). R10 (Astra 9): every process that RUNS a
/// build holds it SHARED for as long as it runs it (`hold_build`) — the
/// attach client from its first step (before any re-exec), and every holder
/// for its whole life; gc removes a build only under it EXCLUSIVE, after
/// re-reading everything it decided on (`ctl::collect_build`). A use and a
/// collection of one build are therefore never interleaved: a use either
/// marked the build before gc re-read it, or began after gc removed it.
pub const BUILD_LOCK: &str = ".lock";

/// A held use of one build (see `BUILD_LOCK`): released when dropped, or
/// when this process execs (the descriptor is close-on-exec) or exits.
#[derive(Debug)]
pub struct BuildUse {
    _lock: std::fs::File,
    /// R14 (A1, Neon 1 R13-4): the installed binary this use holds — the
    /// path a holder started from this build must be exec'd as (after a
    /// reinstall it is NOT `current_exe()`, which names the deleted image).
    pub bin: PathBuf,
}

/// This process's use of its own build: marked used and held. None when
/// this executable is not an installed build (`~/.pulse/rt/<h12>/pulse-hold`)
/// or the build was collected before its use began. Best effort: nothing
/// fails for want of it.
pub fn hold_build() -> Option<BuildUse> {
    let exe = std::env::current_exe().ok()?;
    hold_build_at(&exe, &rt_dir().ok()?)
}

/// `hold_build` for the executable `exe` under the build root `rt`.
pub fn hold_build_at(exe: &Path, rt: &Path) -> Option<BuildUse> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = exe.parent()?;
    // R11 (A4, Neon 1 R10-3): compared as PHYSICAL paths — `current_exe()`
    // is canonical while `rt` comes from `$HOME` when no `PULSE_HOME` is
    // set: under a symlinked home R10 never held (or marked) its build.
    if std::fs::canonicalize(dir.parent()?).ok()? != std::fs::canonicalize(rt).ok()? || exe.file_name()? != "pulse-hold" {
        return None;
    }
    let lockp = dir.join(BUILD_LOCK);
    // A lock opened just before a collection unlinked it guards nothing: it
    // is re-opened (the build re-installed meanwhile has a lock of its own).
    for _ in 0..3 {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lockp)
            .ok()?;
        #[cfg(test)]
        TEST_BUILD_LOCK_OPENED.with(|h| {
            if let Some(hook) = h.borrow_mut().take() {
                hook();
            }
        });
        loop {
            // SAFETY: a valid descriptor this function owns.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH) } == 0 {
                break;
            }
            if errno().kind() != io::ErrorKind::Interrupted {
                return None;
            }
        }
        let same = match (f.metadata(), std::fs::symlink_metadata(&lockp)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        };
        if !same {
            continue;
        }
        // Marked under the lock: a collection deciding under its exclusive
        // lock either sees this mark or finished before this use began.
        mark_used_at(exe);
        return Some(BuildUse { _lock: f, bin: exe.to_path_buf() });
    }
    None
}

/// R13 (A3): what this process's use of its OWN running image came to.
#[derive(Debug)]
pub enum OwnBuild {
    /// The installed build that is this image, held (see `BUILD_LOCK`).
    Held(BuildUse),
    /// R14 (A3, Astra 3b): this image is POSITIVELY not an installed build
    /// — its path was resolved and lies outside `~/.pulse` (a standalone
    /// binary: the harness's, a test's). The only exemption from a hold.
    NotABuild,
    /// This image is (or may be) an installed build and nothing holds it:
    /// collected before its use was held and not installed again, or its
    /// path or the build root could not be resolved (R14: R13 took that for
    /// "not a build"). No holder may be started from it — a session would
    /// run a binary no later Pulse can find, re-exec or keep from gc.
    Unheld(String),
}

/// `hold_own_build_at` for this process: its executable path and its
/// running image (`/proc/self/exe`, readable even once unlinked).
pub fn hold_own_build() -> OwnBuild {
    #[cfg(test)]
    if let Some(f) = TEST_OWN_BUILD.with(|t| t.borrow_mut().take()) {
        return f();
    }
    own_build_from(std::env::current_exe(), rt_dir(), home(), Path::new("/proc/self/exe"))
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: what the next `hold_own_build` of this thread (a forked
    /// holder inherits it) comes to.
    pub static TEST_OWN_BUILD: std::cell::RefCell<Option<Box<dyn FnOnce() -> OwnBuild>>> = std::cell::RefCell::new(None);
}

/// R14 (A3, Astra 3b): the classification behind `hold_own_build` — `exe`
/// the executable path (`current_exe`), `rt` the validated build root,
/// `home` the runtime root it lives under. Only an executable whose path
/// was resolved AND lies outside `<home>/.pulse` is `NotABuild`; every
/// failure to tell is `Unheld` (fail closed).
pub fn own_build_from(exe: io::Result<PathBuf>, rt: io::Result<PathBuf>, home: io::Result<PathBuf>, image: &Path) -> OwnBuild {
    let exe = match exe {
        Ok(e) => e,
        Err(e) => return OwnBuild::Unheld(format!("its executable could not be resolved ({e})")),
    };
    match rt {
        Ok(rt) => hold_own_build_at(&exe, image, &rt),
        Err(e) => {
            // No usable build root: a standalone binary needs none; one that
            // may live under it cannot be held.
            //
            // R16 (A6, Neon 2 N15-4 / Astra 11a): the same fail-closed proof
            // as `hold_own_build_at`'s: `NotABuild` only when `~/.pulse`
            // RESOLVES and `exe` lies outside both its logical and its
            // physical path. R15 fell back to the logical path when it did
            // not resolve — under a symlinked home (`/home -> /var/home`) a
            // physical installed path was then "outside" and went unheld.
            let pulse = home.ok().map(|h| h.join(".pulse"));
            let canon = pulse.as_ref().and_then(|p| std::fs::canonicalize(p).ok());
            match (pulse, canon) {
                (Some(p), Some(c)) if !exe.starts_with(&p) && !exe.starts_with(&c) => OwnBuild::NotABuild,
                _ => OwnBuild::Unheld(format!("its build directory could not be used ({e})")),
            }
        }
    }
}

/// R13 (A3, Opus B R12-1): hold the installed build this process RUNS.
/// `exe` is the path it was started as (`current_exe`: physical, with
/// " (deleted)" once unlinked), `image` a path that reads the running image
/// itself (`/proc/self/exe` in production), `rt` the build root.
///
/// R12 held by PATH only (`hold_build_at`): an attach exec'd from a build
/// that a collection then took — between the exec and its `LOCK_SH`, the
/// collection's whole critical section fits — held nothing and went on to
/// start a holder from the deleted binary. Now the build held must BE the
/// running image (same inode, under the lock); when it is not — collected,
/// or replaced — the image is installed again from itself (content-
/// addressed: `rt/<sha12>`, published under the publish lock like an
/// upload) and that copy is held, after its bytes are checked to be the
/// image's. When even that fails: `Unheld`.
pub fn hold_own_build_at(exe: &Path, image: &Path, rt: &Path) -> OwnBuild {
    let rt_c = match std::fs::canonicalize(rt) {
        Ok(c) => c,
        // R14 (A3): an unresolvable build root proves nothing about `exe`.
        // R15 (A6, Neon 1 F4): nor does a mere path comparison with the
        // LOGICAL root: under a symlinked home (`/home -> /var/home`) `exe`
        // is physical and `rt` is not, so "not under `rt`" was no proof (R14
        // went on as `NotABuild`, unheld). Standalone only when `exe` is
        // positively outside the runtime root `rt` lives in (`~/.pulse`),
        // which must itself resolve — both its logical and physical paths.
        Err(e) => {
            let outside = rt.parent().is_some_and(|pulse| {
                std::fs::canonicalize(pulse).is_ok_and(|pc| !exe.starts_with(rt) && !exe.starts_with(pulse) && !exe.starts_with(&pc))
            });
            return if outside {
                OwnBuild::NotABuild
            } else {
                OwnBuild::Unheld(format!("its build directory could not be resolved ({e})"))
            };
        }
    };
    if !exe.starts_with(&rt_c) && !exe.starts_with(rt) {
        return OwnBuild::NotABuild;
    }
    let ino = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let Some(me) = ino(image) else { return OwnBuild::Unheld("the running image could not be read".into()) };
    // The path it was started as, when that is still a build's binary.
    if exe.file_name().is_some_and(|n| n == "pulse-hold") {
        if let Some(u) = hold_build_at(exe, rt) {
            if ino(exe) == Some(me) {
                return OwnBuild::Held(u);
            }
        }
    }
    // Collected (or replaced) before the use was held: install the image
    // again and hold THAT.
    match reinstall_image(image, &rt_c) {
        Ok(u) => OwnBuild::Held(u),
        Err(why) => OwnBuild::Unheld(why),
    }
}

/// `hold_own_build_at`'s recovery: the image's bytes at `rt/<sha12>/pulse-hold`
/// (reused when a binary with exactly those bytes is there already, else
/// published from an upload temp), held and checked under the hold.
fn reinstall_image(image: &Path, rt: &Path) -> Result<BuildUse, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let bytes = std::fs::read(image).map_err(|e| format!("the running image could not be read ({e})"))?;
    let sha = pulse_hold::sha256_hex(&bytes);
    let dir = rt.join(&sha[..12]);
    let bin = dir.join("pulse-hold");
    let held_ok = |u: BuildUse| -> Option<BuildUse> { (std::fs::read(&bin).ok().map(|b| pulse_hold::sha256_hex(&b)) == Some(sha.clone())).then_some(u) };
    if let Some(u) = hold_build_at(&bin, rt).and_then(held_ok) {
        return Ok(u);
    }
    // The rule a build directory is held to everywhere (`verified_build`):
    // a real directory, ours, nobody else can write it.
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    match std::fs::symlink_metadata(&dir) {
        Ok(md) if md.file_type().is_dir() && md.uid() == euid() && md.mode() & 0o022 == 0 => {}
        Ok(md) => return Err(format!("refusing unsafe build directory {} (uid {} mode {:o})", dir.display(), md.uid(), md.mode() & 0o7777)),
        Err(e) => return Err(format!("its build directory could not be made ({e})")),
    }
    let tmp = dir.join(format!(".up.r{}{}", std::process::id(), pulse_hold::hex(&random_bytes::<4>())));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .and_then(|mut f| f.write_all(&bytes).and_then(|()| f.sync_all()));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("the image could not be written again ({e})"));
    }
    if let Err(why) = super::ctl::publish_at(&tmp, &dir, rt, super::ctl::PUBLISH_WAIT) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("the image could not be installed again ({why})"));
    }
    hold_build_at(&bin, rt).and_then(held_ok).ok_or_else(|| "the build installed again was taken before it was held".into())
}

/// R11 (A1, Astra 9): the STABLE publication lock (`~/.pulse/rt/.publish.lock`,
/// never removed — gc removes build directories only). An upload's
/// `pulse-hold publish` holds it SHARED across its rename into place; gc
/// holds it EXCLUSIVE across every build removal. A build R10's gc judged
/// unused could have a fresh binary renamed into it between the judgement
/// and the removal; under this lock it cannot.
pub const PUBLISH_LOCK: &str = ".publish.lock";

/// Open `rt/PUBLISH_LOCK` (never through a symlink) and `flock` it with
/// `op` (`LOCK_SH`/`LOCK_EX`, possibly `| LOCK_NB`: then `WouldBlock`
/// when taken). Released when the file is dropped.
pub fn publish_lock(rt: &Path, op: i32) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(rt.join(PUBLISH_LOCK))?;
    loop {
        // SAFETY: a valid descriptor this function owns.
        if unsafe { libc::flock(f.as_raw_fd(), op) } == 0 {
            return Ok(f);
        }
        let e = errno();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: run once when `hold_build_at` has opened the build lock
    /// and has not locked it yet (a collection at exactly that point).
    pub static TEST_BUILD_LOCK_OPENED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

/// N10: `bin` was used now (its mtime is the last use): a gc of ANY build
/// keeps a build used within its window. Best effort.
pub fn mark_used_at(bin: &Path) {
    let p = cstr(&bin.to_string_lossy());
    // SAFETY: a NULL times pointer sets both times to now.
    unsafe {
        libc::utimensat(libc::AT_FDCWD, p.as_ptr(), std::ptr::null(), 0);
    }
}

/// Seconds since the epoch (sidecar timestamps).
pub fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{build_dir_name, build_label};

    /// A corrupt or hostile sidecar `build` never panics a slice and never
    /// becomes a path.
    #[test]
    fn build_names_from_sidecars_are_checked() {
        let sha = "0123456789abcdef".repeat(4);
        assert_eq!(build_dir_name(&sha), Some("0123456789ab"));
        assert_eq!(build_dir_name("0123456789a"), None, "too short");
        assert_eq!(build_dir_name("0123456789abcdef"), None, "R10: twelve hex digits are not a build identity");
        assert_eq!(build_dir_name(&format!("{}z", &sha[..63])), None, "R10: 64 characters, not all hex");
        assert_eq!(build_dir_name(&format!("{sha}0")), None, "R10: longer than an identity");
        assert_eq!(build_dir_name("../../../etc/x"), None);
        assert_eq!(build_dir_name("éééééééééééé"), None, "not hex (and a slice at 12 bytes would split a char)");
        assert_eq!(build_label("0123é456789abcdef"), "0123");
        assert_eq!(build_label(&sha), "0123456789ab");
    }
}
