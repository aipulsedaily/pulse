//! The side-lane commands Pulse runs over `ssh -o BatchMode=yes … pulse-hold
//! <cmd>`, plus the internal `__hold` entry and the harness tools.

use std::io::{BufRead, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pulse_hold::wire::{self, C2H, H2C};
use pulse_hold::PROTO;

use super::attach::{detach_stdio, read_secret_fd};
use super::holder::{self, HoldArgs};
use super::sys;

fn ctl(run: &Path, id: &str, msg: &C2H) -> Result<H2C, String> {
    let sock = run.join(format!("{id}.sock"));
    let mut s = UnixStream::connect(&sock).map_err(|e| format!("no session {id}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    wire::write_frame(&mut s, msg).map_err(|e| e.to_string())?;
    wire::read_frame::<H2C>(&mut s).map_err(|e| e.to_string())
}

/// Every session in the run dir, one JSON object per line. A sidecar whose
/// holder is dead is reported `stale` and garbage-collected.
pub fn cmd_ls() -> i32 {
    let run = match sys::run_dir() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("pulse-hold: {e}");
            return 4;
        }
    };
    let mut ids: Vec<String> = std::fs::read_dir(&run)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.strip_suffix(".json").filter(|id| sys::valid_id(id)).map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    let mut out = std::io::stdout().lock();
    for id in ids {
        match ctl(&run, &id, &C2H::Ls) {
            Ok(H2C::Reply(r)) => {
                let _ = writeln!(out, "{r}");
            }
            _ => {
                let _ = writeln!(out, "{{\"id\":\"{id}\",\"stale\":true}}");
                gc_session_if_dead(&run, &id);
            }
        }
    }
    0
}

pub fn cmd_kill(id: &str) -> i32 {
    if !sys::valid_id(id) {
        eprintln!("pulse-hold kill: bad id");
        return 2;
    }
    let run = match sys::run_dir() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("pulse-hold: {e}");
            return 4;
        }
    };
    match ctl(&run, id, &C2H::Kill) {
        Ok(H2C::Reply(r)) => {
            println!("{r}");
            0
        }
        Ok(_) => 1,
        Err(e) => {
            // Already gone is success for a kill.
            gc_session_if_dead(&run, id);
            println!("gone ({e})");
            0
        }
    }
}

/// The holder's screen (secret on stdin as one hex line — harness/debug).
pub fn cmd_screen(id: &str) -> i32 {
    let run = match sys::run_dir() {
        Ok(r) => r,
        Err(_) => return 4,
    };
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    let secret = pulse_hold::unhex(line.trim()).unwrap_or_default();
    match ctl(&run, id, &C2H::Screen { secret }) {
        Ok(H2C::Reply(r)) => {
            print!("{r}");
            0
        }
        Ok(H2C::Refused(r)) => {
            eprintln!("refused: {r}");
            1
        }
        _ => 3,
    }
}

fn pid_of(run: &Path, id: &str) -> Option<i32> {
    let meta = std::fs::read_to_string(run.join(format!("{id}.json"))).ok()?;
    let v: serde_json::Value = serde_json::from_str(&meta).ok()?;
    v["pid"].as_i64().map(|p| p as i32)
}

fn gc_session_if_dead(run: &Path, id: &str) {
    let dead = pid_of(run, id).is_none_or(|p| !sys::alive(p));
    if dead && UnixStream::connect(run.join(format!("{id}.sock"))).is_err() {
        holder::cleanup(run, id);
        let _ = std::fs::remove_file(run.join(format!("{id}.log")));
        let _ = std::fs::remove_file(run.join(format!("{id}.log.1")));
    }
}

/// Executables live holders run from (their `/proc/<pid>/exe` targets).
fn live_exes(run: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir(run) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Some(id) = n.strip_suffix(".json") {
                if let Some(pid) = pid_of(run, id).filter(|&p| sys::alive(p)) {
                    if let Ok(t) = std::fs::read_link(format!("/proc/{pid}/exe")) {
                        let s = t.to_string_lossy();
                        v.push(PathBuf::from(s.trim_end_matches(" (deleted)")));
                    }
                }
            }
        }
    }
    v
}

/// Remove stale sockets/sidecars, then content-addressed binaries that are
/// neither this one, nor the executable of a live holder, nor the most
/// recent other version (kept for the previous Pulse). Never follows a
/// symlink and never touches anything outside `~/.pulse/rt`.
pub fn cmd_gc() -> i32 {
    match gc() {
        Some(n) => {
            println!("gc: removed {n} old version(s)");
            0
        }
        None => 4,
    }
}

/// The collection itself (silent: every attach runs it in the background).
pub fn gc() -> Option<usize> {
    let (Ok(run), Ok(rt)) = (sys::run_dir(), sys::rt_dir()) else { return None };
    if let Ok(rd) = std::fs::read_dir(&run) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Some(id) = n.strip_suffix(".json").or_else(|| n.strip_suffix(".sock")) {
                if sys::valid_id(id) {
                    gc_session_if_dead(&run, id);
                }
            }
        }
    }
    let me = std::env::current_exe().ok();
    let live = live_exes(&run);
    let mut others: Vec<(u64, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&rt) {
        for e in rd.flatten() {
            let p = e.path();
            let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
            if !md.is_dir() || md.uid() != sys::euid() {
                continue;
            }
            let bin = p.join("pulse-hold");
            let in_use = me.as_ref().is_some_and(|m| m.starts_with(&p)) || live.iter().any(|l| l.starts_with(&p));
            if in_use {
                continue;
            }
            // An upload in flight (tmp file younger than 10 min) is never
            // collected out from under the uploader.
            let busy = std::fs::read_dir(&p).map(|rd| {
                rd.flatten().any(|f| {
                    f.file_name().to_string_lossy().contains(".tmp")
                        && f.metadata()
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .is_none_or(|age| age < Duration::from_secs(600))
                })
            });
            if busy.unwrap_or(true) {
                continue;
            }
            let mtime = std::fs::metadata(&bin).map(|m| m.mtime() as u64).unwrap_or(0);
            others.push((mtime, p));
        }
    }
    others.sort();
    // Keep the newest "other" version: the previous Pulse may still attach.
    others.pop();
    let mut n = 0;
    for (_, p) in others {
        let _ = std::fs::remove_file(p.join("pulse-hold"));
        if std::fs::remove_dir(&p).is_ok() {
            n += 1;
        }
    }
    Some(n)
}

/// Verify this executable against an expected sha256 and that `~/.pulse` is
/// usable (exists or can be created 0700, ours, not group/other accessible).
/// Running at all proves the home is not `noexec` and the arch is right.
pub fn cmd_self_check(expect: &str) -> i32 {
    let me = sys::self_sha();
    if me.is_empty() || !me.eq_ignore_ascii_case(expect) {
        println!("FAIL sha {me}");
        return 1;
    }
    if let Err(e) = sys::run_dir().and_then(|_| sys::rt_dir()) {
        println!("FAIL dir {e}");
        return 1;
    }
    println!("ok {} {}", std::env::consts::ARCH, &me[..12]);
    0
}

pub fn cmd_version() -> i32 {
    let sha = sys::self_sha();
    println!(
        "pulse-hold {} proto {PROTO} build {}",
        env!("CARGO_PKG_VERSION"),
        &sha[..sha.len().min(12)]
    );
    0
}

pub fn cmd_render(args: &[String]) -> i32 {
    let (Some(path), Some(c), Some(r)) = (args.first(), args.get(1), args.get(2)) else {
        eprintln!("usage: render <file> <cols> <rows> [--screen]");
        return 2;
    };
    let Ok(bytes) = std::fs::read(path) else { return 1 };
    let (all, screen) = pulse_hold::engine::render(&bytes, c.parse().unwrap_or(80), r.parse().unwrap_or(24));
    if args.iter().any(|a| a == "--screen") {
        print!("{screen}");
    } else {
        for l in all {
            println!("{l}");
        }
    }
    0
}

/// `__hold`: the systemd-scope entry (a holder started through
/// `systemd-run --user --scope` re-enters here).
pub fn cmd_hold(args: &[String]) -> i32 {
    let mut id = String::new();
    let (mut cols, mut rows) = (80u16, 24u16);
    let mut reap_days = 14;
    let mut ring_mb = 48;
    let mut persist = String::new();
    let mut fd = -1;
    let mut cmd = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let v = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--id" => id = v,
            "--size" => {
                if let Some((c, r)) = v.split_once('x') {
                    cols = c.parse().unwrap_or(80);
                    rows = r.parse().unwrap_or(24);
                }
            }
            "--reap-days" => reap_days = v.parse().unwrap_or(14),
            "--ring-mb" => ring_mb = v.parse().unwrap_or(48),
            "--persist" => persist = v,
            "--secret-fd" => fd = v.parse().unwrap_or(-1),
            "--" => {
                cmd = args[i + 1..].to_vec();
                break;
            }
            _ => {
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    if !sys::valid_id(&id) || fd < 0 {
        return 2;
    }
    let secret = read_secret_fd(fd);
    detach_stdio(&[]);
    holder::holder_main(HoldArgs {
        id,
        cols,
        rows,
        cmd,
        secret,
        reap_days,
        ring_mb,
        persist,
    })
}

pub fn cmd_logind() -> i32 {
    let v = super::logind::verdict();
    println!("{{\"persist\":\"{}\",\"scope\":{}}}", v.verdict, v.use_scope);
    0
}
