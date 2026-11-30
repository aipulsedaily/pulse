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

pub fn home() -> io::Result<PathBuf> {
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

/// `~/.pulse/run`, validated: sockets, sidecars, logs, agent links.
pub fn run_dir() -> io::Result<PathBuf> {
    let p = pulse_dir()?.join("run");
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

pub fn alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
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

/// The running executable's bytes (`/proc/self/exe`), for self-check and the
/// build hash reported in `hattach`.
pub fn self_sha() -> String {
    std::fs::read("/proc/self/exe")
        .map(|b| pulse_hold::sha256_hex(&b))
        .unwrap_or_default()
}

/// Seconds since the epoch (sidecar timestamps).
pub fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
