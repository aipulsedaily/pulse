//! Review round 11, section A (holder side).
//!
//! A3 (Astra 3, Opus B R10-1): the attach client's read for the secret
//! (`attach::read_secret`, the production function `cmd_attach` calls) owns
//! its tty until Pulse said which — the credential or this read's refusal —
//! and otherwise ENDS (never a plain shell a late credential would reach).
//! The test plays Pulse on a pipe pair; its barriers are the close notice
//! the read itself writes and the pipe drained by the read, never a sleep.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::time::Duration;

use pulse_hold::verbs;

use super::attach::{hauth_closed_json, read_secret, AuthRead, AuthWaits};

/// A pipe: (read end, write end).
fn pipe() -> (File, File) {
    let mut p = [0i32; 2];
    // SAFETY: two fds for a fresh pipe.
    assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
    // SAFETY: both fds are fresh and owned from here on.
    unsafe { (File::from_raw_fd(p[0]), File::from_raw_fd(p[1])) }
}

/// The read, on its own thread, over a "tty" the test writes (`tty`) and an
/// output the test reads (`out`).
struct Reader {
    tty: Option<File>,
    tty_rd: RawFd,
    out: File,
    seen: Vec<u8>,
    done: std::thread::JoinHandle<String>,
}

const NONCE: &str = "0a1b2c3d";

fn start(waits: AuthWaits) -> Reader {
    let (in_rd, in_wr) = pipe();
    let (out_rd, out_wr) = pipe();
    let tty_rd = in_rd.as_raw_fd();
    let done = spawn_bounded(move || {
        let mut out_wr = out_wr;
        let r = read_secret(in_rd.as_raw_fd(), &mut out_wr, NONCE, waits);
        drop(in_rd);
        match r {
            AuthRead::Got(a) if a.secret == [5u8; 32] && a.htok == "beef" => format!("got:{}", String::from_utf8_lossy(&a.rest)),
            AuthRead::Got(_) => "got-wrong".into(),
            AuthRead::Refused => "refused".into(),
            AuthRead::Closed(_) => "closed".into(),
        }
    });
    Reader { tty: Some(in_wr), tty_rd, out: out_rd, seen: Vec::new(), done }
}

/// R15 (A8): the reader threads of these tests, bounded — at most
/// `READERS_MAX` at once across the (parallel) test binary — and a thread
/// creation refused for want of resources (`EAGAIN`: the holder tests'
/// child processes and threads count against the user's process limit) is
/// retried, boundedly, instead of failing the test. R14: one of 40
/// repetitions failed `type_ahead_past_the_cap…` at exactly that spawn
/// (it also spawned a second, feeder thread; it no longer does).
const READERS_MAX: usize = 2;
static READERS: (std::sync::Mutex<usize>, std::sync::Condvar) = (std::sync::Mutex::new(0), std::sync::Condvar::new());

/// The running reader's place among `READERS_MAX` (given back as it ends).
struct ReaderSlot;
impl Drop for ReaderSlot {
    fn drop(&mut self) {
        *READERS.0.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        READERS.1.notify_one();
    }
}

fn spawn_bounded<F: FnOnce() -> String + Send + 'static>(body: F) -> std::thread::JoinHandle<String> {
    {
        let mut n = READERS.0.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= READERS_MAX {
            n = READERS.1.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
    }
    // The body stays here until a thread really started (a refused spawn
    // drops only its clone of the cell).
    let cell = std::sync::Arc::new(std::sync::Mutex::new(Some(body)));
    let t0 = std::time::Instant::now();
    loop {
        let c = cell.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            let _slot = ReaderSlot;
            let f = c.lock().unwrap_or_else(|e| e.into_inner()).take();
            f.map(|f| f()).unwrap_or_default()
        });
        match spawned {
            Ok(h) => return h,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && t0.elapsed() < Duration::from_secs(60) => {
                // Resources come back as other tests' threads end: a
                // bounded back-off, not a synchronisation.
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                drop(ReaderSlot);
                panic!("the reader thread could not be started: {e}");
            }
        }
    }
}

impl Reader {
    /// Barrier: block until the read has written its close notice.
    fn await_close_notice(&mut self) {
        let notice = verbs::osc(NONCE, verbs::HAUTH, &hauth_closed_json());
        let mut b = [0u8; 256];
        while memchr::memmem::find(&self.seen, &notice).is_none() {
            let n = self.out.read(&mut b).expect("the read's output");
            assert!(n > 0, "the read ended without a close notice; it wrote {:?}", String::from_utf8_lossy(&self.seen));
            self.seen.extend_from_slice(&b[..n]);
        }
    }

    /// Barrier: the read has taken in everything typed so far.
    fn await_drained(&self) {
        loop {
            let mut n: libc::c_int = 0;
            // SAFETY: FIONREAD into an int, on the pipe's read end (still
            // open: the reader thread owns it until it returns).
            assert_eq!(unsafe { libc::ioctl(self.tty_rd, libc::FIONREAD, &mut n) }, 0);
            if n == 0 {
                return;
            }
            std::thread::yield_now();
        }
    }

    fn type_bytes(&mut self, b: &[u8]) {
        self.tty.as_mut().unwrap().write_all(b).unwrap();
    }

    fn outcome(self) -> String {
        let Reader { tty, out, done, .. } = self;
        let r = done.join().unwrap();
        drop((tty, out));
        r
    }
}

fn credential() -> Vec<u8> {
    let mut l = verbs::secret_line(&[5u8; 32], "beef").trim_end_matches('\r').as_bytes().to_vec();
    l.extend_from_slice(verbs::SECRET_INERT_TRAILER);
    l
}

fn refusal(nonce: &str) -> Vec<u8> {
    format!("{}\x15", verbs::noauth_line(nonce)).into_bytes()
}

const SHORT: Duration = Duration::from_millis(150);
const LONG: Duration = Duration::from_secs(60);

/// Its own wait over, Pulse silent: the read says so, waits on, and then
/// ENDS — it never reports the tty free for a plain shell (R10 exec'd one
/// at its deadline: a credential typed late reached that shell).
#[test]
fn a_read_whose_wait_ran_out_ends_without_a_shell() {
    let mut r = start(AuthWaits { ask: SHORT, ack: SHORT, trailer: SHORT, spawn: SHORT, handshake: super::attach::HANDSHAKE_WAIT });
    r.type_bytes(b"typed ahead");
    r.await_close_notice();
    assert_eq!(r.outcome(), "closed");
}

/// The credential coming after the close notice (Pulse late) is still the
/// READ's: the reader owns the tty until Pulse said which.
#[test]
fn a_late_credential_is_still_the_reads() {
    let mut r = start(AuthWaits { ask: SHORT, ack: LONG, trailer: LONG, spawn: LONG, handshake: super::attach::HANDSHAKE_WAIT });
    r.type_bytes(b"ls ");
    r.await_close_notice();
    r.type_bytes(&credential());
    assert_eq!(r.outcome(), "got:ls ");
}

/// Only Pulse's refusal for THIS read frees the tty — another read's
/// refusal or a CR-ended one does not; after this read's, nothing can
/// follow (Pulse writes at most one of credential and refusal per read).
#[test]
fn only_this_reads_refusal_frees_the_tty() {
    let mut r = start(AuthWaits { ask: SHORT, ack: LONG, trailer: LONG, spawn: LONG, handshake: super::attach::HANDSHAKE_WAIT });
    r.await_close_notice();
    r.type_bytes(&refusal("ffffffff"));
    r.type_bytes(format!("{}\r", verbs::noauth_line(NONCE)).as_bytes());
    r.await_drained();
    r.type_bytes(&refusal(NONCE));
    assert_eq!(r.outcome(), "refused");
}

/// Another read's refusal never frees this one: with Pulse silent after
/// it, the read ends — no shell.
#[test]
fn another_reads_refusal_frees_nothing() {
    let mut r = start(AuthWaits { ask: SHORT, ack: SHORT, trailer: SHORT, spawn: SHORT, handshake: super::attach::HANDSHAKE_WAIT });
    r.await_close_notice();
    r.type_bytes(&refusal("ffffffff"));
    assert_eq!(r.outcome(), "closed");
}

/// The tty gone (EOF) while waiting: the read ends — no shell.
#[test]
fn an_eof_ends_the_read_without_a_shell() {
    let mut r = start(AuthWaits { ask: LONG, ack: LONG, trailer: LONG, spawn: LONG, handshake: super::attach::HANDSHAKE_WAIT });
    r.type_bytes(b"ls");
    drop(r.tty.take());
    assert_eq!(r.outcome(), "closed");
}

/// Type-ahead past the cap does not end the read either: it closes early
/// (the notice) and still takes Pulse's word.
#[test]
fn type_ahead_past_the_cap_closes_the_read_but_keeps_it() {
    let mut r = start(AuthWaits { ask: LONG, ack: LONG, trailer: LONG, spawn: LONG, handshake: super::attach::HANDSHAKE_WAIT });
    let junk = vec![b'j'; (256 << 10) + 8192];
    // R15 (A8): typed from THIS thread (no feeder thread to start): the
    // read drains the pipe as it fills, and its close notice (well under a
    // pipe's capacity) never blocks it.
    r.type_bytes(&junk);
    r.await_close_notice();
    r.type_bytes(&credential());
    let got = r.outcome();
    assert!(got.starts_with("got:jjj"), "{}", &got[..got.len().min(40)]);
}

/// The credential's trailer arriving in a later read is awaited and
/// consumed — not handed to the session as the user's first input.
#[test]
fn a_split_trailer_is_awaited_and_consumed() {
    let mut r = start(AuthWaits { ask: LONG, ack: LONG, trailer: LONG, spawn: LONG, handshake: super::attach::HANDSHAKE_WAIT });
    let c = credential();
    r.type_bytes(&c[..c.len() - 2]);
    r.await_drained();
    // One write (< PIPE_BUF: one read): the trailer's rest, then typing.
    r.type_bytes(&[&c[c.len() - 2..], b"pwd"].concat());
    assert_eq!(r.outcome(), "got:pwd");
}

// ---------------------------------------------------------------------------
// A1 (Astra 9): publication vs collection; a binary set aside is never lost.
// A4 (Neon 1 R10-3): "this build" judged on physical paths.
// The concurrent party acts at a named point of the production collection
// (`ctl::TEST_GC_POINT`); faults are injected into `put_back`'s two calls.
// ---------------------------------------------------------------------------

use super::ctl::{self, gc_at, publish_at};
use super::r10_a_tests::{at_point, build, kept_why, layout, no_point};
use super::sys;
use std::path::{Path, PathBuf};

/// An upload temp holding `bytes` in build directory `p`.
fn upload_temp(p: &Path, bytes: &[u8]) -> PathBuf {
    let t = p.join(".up.R11aaa");
    std::fs::write(&t, bytes).unwrap();
    t
}

/// The `.gc.*` entries in build directory `p`.
fn set_aside(p: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(p)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".gc."))
        .map(|e| e.path())
        .collect()
}

/// A publication (`pulse-hold publish`) never lands while a collection
/// removes builds: at the collection's last judgement of a build (its
/// locks held, nothing removed yet) a publication into that very build is
/// refused; once the collection is over it lands — the fresh binary in
/// place and marked. (R10: uploaders took no lock; a fresh binary renamed
/// in there was caught only by rename-then-judge, whose restore could fail.)
#[test]
fn a_publication_never_interleaves_with_a_collection() {
    let (base, root, run, rt) = layout("publish");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    let temp = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (t2, rt2) = (temp.clone(), rt.clone());
    at_point("validated", move |p| {
        let t = upload_temp(p, b"fresh upload");
        let r = publish_at(&t, p, &rt2, Duration::ZERO);
        assert!(r.as_ref().is_err_and(|w| w.contains("collection")), "a publication during a collection is refused: {r:?}");
        *t2.borrow_mut() = Some(t);
    });
    let r = gc_at(&root, &run, &rt, Some(me));
    no_point();
    let t = temp.borrow_mut().take().expect("premise: the collection reached its last judgement");
    publish_at(&t, old.parent().unwrap(), &rt, Duration::ZERO).expect("after the collection, it publishes");
    assert_eq!(std::fs::read(&old).ok().as_deref(), Some(&b"fresh upload"[..]), "the published binary is in place: {r:?}");
    assert!(ctl::recently_used(&old), "published = marked used");
    let _ = std::fs::remove_dir_all(&base);
}

/// The collection itself backs off while a publication holds the lock:
/// nothing is collected, and it says why. Control: collected after.
#[test]
fn a_collection_backs_off_from_a_publication() {
    let (base, root, run, rt) = layout("publishing");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    let held = sys::publish_lock(&rt, libc::LOCK_SH).unwrap();
    let r = gc_at(&root, &run, &rt, Some(me.clone()));
    assert!(old.exists(), "{r:?}");
    assert_eq!(kept_why(&r, "cccccccccccc").as_deref(), Some("an upload is publishing a build"), "{r:?}");
    drop(held);
    let r = gc_at(&root, &run, &rt, Some(me));
    assert!(!old.exists(), "control: collected once no publication runs: {r:?}");
    let _ = std::fs::remove_dir_all(&base);
}

/// An older uploader (a plain `mv`, no lock) lands a fresh binary between
/// the judgement and the set-aside; putting it back FAILS (no hard link,
/// no no-replace rename): the binary is kept, set aside — never unlinked
/// (R10 unlinked it whatever the link did) — and the next collection puts
/// it back under its name.
#[test]
fn a_fresh_binary_that_cannot_be_put_back_is_kept() {
    let (base, root, run, rt) = layout("putback");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    at_point("validated", move |p| {
        std::fs::rename(upload_temp(p, b"legacy upload"), p.join("pulse-hold")).unwrap();
    });
    ctl::TEST_PUT_BACK_FAULT.with(|f| *f.borrow_mut() = Some((libc::EPERM, Some(libc::EINVAL))));
    let r = gc_at(&root, &run, &rt, Some(me.clone()));
    no_point();
    ctl::TEST_PUT_BACK_FAULT.with(|f| *f.borrow_mut() = None);
    let aside = set_aside(old.parent().unwrap());
    assert_eq!(aside.len(), 1, "the binary stays set aside: {r:?}");
    assert_eq!(std::fs::read(&aside[0]).unwrap(), b"legacy upload");
    assert!(kept_why(&r, "cccccccccccc").is_some_and(|w| w.contains("could not be put back")), "{r:?}");
    // The next collection puts it back.
    let r = gc_at(&root, &run, &rt, Some(me));
    assert_eq!(std::fs::read(&old).ok().as_deref(), Some(&b"legacy upload"[..]), "put back by the next collection: {r:?}");
    assert!(kept_why(&r, "cccccccccccc").is_some_and(|w| w.contains("put back")), "{r:?}");
    assert!(set_aside(old.parent().unwrap()).is_empty());
    let _ = std::fs::remove_dir_all(&base);
}

/// Hard links failing (a filesystem without them), the set-aside inode is
/// MOVED back (no-replace rename): the binary is in place at once.
#[test]
fn a_fresh_binary_is_moved_back_when_it_cannot_be_linked() {
    let (base, root, run, rt) = layout("moveback");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    at_point("validated", move |p| {
        std::fs::rename(upload_temp(p, b"legacy upload"), p.join("pulse-hold")).unwrap();
    });
    ctl::TEST_PUT_BACK_FAULT.with(|f| *f.borrow_mut() = Some((libc::EPERM, None)));
    let r = gc_at(&root, &run, &rt, Some(me));
    no_point();
    ctl::TEST_PUT_BACK_FAULT.with(|f| *f.borrow_mut() = None);
    assert_eq!(std::fs::read(&old).ok().as_deref(), Some(&b"legacy upload"[..]), "moved back: {r:?}");
    assert_eq!(kept_why(&r, "cccccccccccc").as_deref(), Some("replaced by an upload during the collection"), "{r:?}");
    assert!(set_aside(old.parent().unwrap()).is_empty());
    let _ = std::fs::remove_dir_all(&base);
}

/// A newer binary took the name while the fresh one was set aside: it is
/// never clobbered (AlreadyExists — the set-aside copy of the same
/// content-addressed build goes).
#[test]
fn a_binary_that_took_the_name_meanwhile_is_never_clobbered() {
    let (base, root, run, rt) = layout("clobber");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    ctl::TEST_GC_POINT.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |what: &str, p: &Path| {
            if what == "validated" {
                std::fs::rename(upload_temp(p, b"first upload"), p.join("pulse-hold")).unwrap();
            } else if what == "aside" {
                std::fs::rename(upload_temp(p, b"second upload"), p.join("pulse-hold")).unwrap();
            }
        }))
    });
    let r = gc_at(&root, &run, &rt, Some(me));
    no_point();
    assert_eq!(std::fs::read(&old).ok().as_deref(), Some(&b"second upload"[..]), "the newer binary is kept: {r:?}");
    assert!(set_aside(old.parent().unwrap()).is_empty(), "the set-aside copy goes: {r:?}");
    let _ = std::fs::remove_dir_all(&base);
}

/// A4: under a home reached through a symlink (no `PULSE_HOME`), the
/// canonical executable still holds and marks its build (R10: `None`).
#[test]
fn a_symlinked_home_still_holds_its_build() {
    let (base, _root, _run, rt) = layout("symhold");
    let bin = build(&rt, "aaaaaaaaaaaa", 200);
    let link = base.with_extension("link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&base, &link).unwrap();
    let canonical_exe = std::fs::canonicalize(&bin).unwrap();
    let held = sys::hold_build_at(&canonical_exe, &link.join("rt"));
    assert!(held.is_some(), "held through the logical build root");
    assert!(ctl::recently_used(&bin), "and marked used");
    drop(held);
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&base);
}

/// A4: gc through a logical build root still knows its own build.
#[test]
fn gc_knows_its_own_build_under_a_symlinked_home() {
    let (base, root, run, rt) = layout("symgc");
    let mine = build(&rt, "aaaaaaaaaaaa", 200);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let link = base.with_extension("link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&base, &link).unwrap();
    let r = gc_at(&root, &run, &link.join("rt"), Some(std::fs::canonicalize(&mine).unwrap()));
    assert!(mine.exists(), "its own build is never collected: {r:?}");
    assert_eq!(kept_why(&r, "aaaaaaaaaaaa").as_deref(), Some("this build"), "{r:?}");
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&base);
}
