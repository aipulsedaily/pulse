//! Review round 10, section A: build gc against concurrent use (Astra 9),
//! its diagnostics (Opus B R9-4) and clock skew (Neon 2 N9-5). Every test
//! drives the production collection (`ctl::gc_at`) and the production use
//! path (`sys::hold_build_at`, which `cmd_attach`, `holder_main` and the
//! re-exec call); a concurrent party acts at a named point of the
//! collection (`ctl::TEST_GC_POINT`) or of the use (`sys::TEST_BUILD_LOCK_OPENED`)
//! — a barrier on the production path, never a sleep.

use std::cell::RefCell;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::ctl::{self, gc_at, live_builds, recently_used, GcReport};
use super::sys::{self, BuildUse};

/// A fresh scratch layout: (base, run root, this machine's run dir, rt).
pub(super) fn layout(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("pulse-r10a-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (root, rt) = (base.join("run"), base.join("rt"));
    let run = root.join("m1");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::create_dir_all(&rt).unwrap();
    (base, root, run, rt)
}

/// Set `p`'s times to `secs` ago (negative: in the future).
pub(super) fn age(p: &Path, secs: i64) {
    let t = libc::timespec { tv_sec: (sys::now_s() as i64 - secs) as _, tv_nsec: 0 };
    let c = sys::cstr(&p.to_string_lossy());
    assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [t, t].as_ptr(), 0) }, 0, "premise: dated {}", p.display());
}

/// A build directory `rt/name` whose binary was last used `days` ago (the
/// directory itself old enough to be judged).
pub(super) fn build(rt: &Path, name: &str, days: i64) -> PathBuf {
    let d = rt.join(name);
    std::fs::create_dir_all(&d).unwrap();
    let bin = d.join("pulse-hold");
    std::fs::write(&bin, name.as_bytes()).unwrap();
    age(&bin, days * 86_400);
    age(&d, 3600);
    bin
}

pub(super) fn kept_why(r: &GcReport, name: &str) -> Option<String> {
    r.kept.iter().find(|(n, _)| n == name).map(|(_, w)| w.clone())
}

/// Run `f` at the named point of the next collections on this thread.
pub(super) fn at_point(point: &'static str, mut f: impl FnMut(&Path) + 'static) {
    ctl::TEST_GC_POINT.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |what: &str, p: &Path| {
            if what == point {
                f(p)
            }
        }))
    });
}

/// Run `f` at every named point of the next collections on this thread.
fn at_point_any(f: impl FnMut(&str, &Path) + 'static) {
    ctl::TEST_GC_POINT.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

pub(super) fn no_point() {
    ctl::TEST_GC_POINT.with(|h| *h.borrow_mut() = None);
}

/// Astra 9: a process that RUNS a build holds it (`hold_build`) — here one
/// that took it right after gc chose the build (its last mark long ago: a
/// holder running for weeks). gc skips the build while it is held, however
/// old its mark; control: released, the same build is collected.
#[test]
fn a_build_in_use_is_never_collected_from_under_its_user() {
    let (base, root, run, rt) = layout("inuse");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    let held: Rc<RefCell<Option<BuildUse>>> = Rc::default();
    let (h2, rt2, old2) = (held.clone(), rt.clone(), old.clone());
    at_point("selected", move |p| {
        if p.ends_with("cccccccccccc") && h2.borrow().is_none() {
            *h2.borrow_mut() = Some(sys::hold_build_at(&old2, &rt2).expect("premise: the use is held"));
            // Its mark is old: only the hold can protect it.
            age(&old2, 200 * 86_400);
        }
    });
    let r = gc_at(&root, &run, &rt, Some(me.clone()));
    no_point();
    assert!(held.borrow().is_some(), "premise: the use began after selection");
    assert!(old.exists(), "a held build is never collected: {r:?}");
    assert!(kept_why(&r, "cccccccccccc").is_some_and(|w| w.contains("in use")), "said why: {r:?}");
    // Control: released — collected. (The use's lock made its directory
    // young: dated old again, or that alone would keep it.)
    held.borrow_mut().take();
    age(old.parent().unwrap(), 3600);
    let r = gc_at(&root, &run, &rt, Some(me));
    assert!(!old.exists() && r.removed == ["cccccccccccc"], "control: released, collected: {r:?}");
    let _ = std::fs::remove_dir_all(&base);
}

/// Astra 9: the use is marked AFTER gc's scan chose the build (the real
/// marking path, its hold already released). gc re-reads the mark under its
/// lock and keeps the build.
#[test]
fn a_use_marked_after_selection_keeps_the_build() {
    let (base, root, run, rt) = layout("marked");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    let (rt2, old2) = (rt.clone(), old.clone());
    at_point("selected", move |p| {
        if p.ends_with("cccccccccccc") {
            drop(sys::hold_build_at(&old2, &rt2).expect("premise: marked"));
        }
    });
    let r = gc_at(&root, &run, &rt, Some(me));
    no_point();
    assert!(old.exists(), "a build used since the scan is kept: {r:?}");
    assert_eq!(kept_why(&r, "cccccccccccc").as_deref(), Some("used since the scan"), "{r:?}");
    let _ = std::fs::remove_dir_all(&base);
}

/// Astra 9: a session naming the build is PUBLISHED after the scan chose it
/// (its sidecar written then). gc enumerates the sessions again under its
/// lock and keeps the build.
#[test]
fn a_session_published_after_selection_keeps_its_build() {
    let (base, root, run, rt) = layout("published");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    let run2 = run.clone();
    at_point("selected", move |p| {
        if p.ends_with("cccccccccccc") {
            let full = format!("cccccccccccc{}", "0".repeat(52));
            std::fs::write(run2.join("a0000000-0000-0000-0000-0000000000c1.json"), format!(r#"{{"pid":1,"build":"{full}"}}"#)).unwrap();
        }
    });
    let r = gc_at(&root, &run, &rt, Some(me));
    no_point();
    assert!(old.exists(), "a build a session runs since the scan is kept: {r:?}");
    assert!(kept_why(&r, "cccccccccccc").is_some_and(|w| w.contains("a session runs it")), "{r:?}");
    let _ = std::fs::remove_dir_all(&base);
}

/// Astra 9: from the moment gc has re-read everything until the build is
/// gone, it holds the build's lock EXCLUSIVELY — no use can begin (and mark
/// a binary about to be deleted) in between.
#[test]
fn the_collector_holds_the_build_until_it_is_gone() {
    let (base, root, run, rt) = layout("excl");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    // A would-be user's descriptor of the lock, opened once gc has re-read
    // everything; it tries a shared lock there and again once the build is
    // gone (the lock file unlinked, its inode still the one gc holds).
    let probed: Rc<RefCell<Vec<(String, bool)>>> = Rc::default();
    let user: Rc<RefCell<Option<std::fs::File>>> = Rc::default();
    let (p2, u2) = (probed.clone(), user.clone());
    at_point_any(move |what, p| {
        if what == "validated" {
            *u2.borrow_mut() = Some(std::fs::OpenOptions::new().read(true).open(p.join(sys::BUILD_LOCK)).expect("premise: the lock exists"));
        }
        if let Some(f) = u2.borrow().as_ref() {
            let shared = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
            p2.borrow_mut().push((what.to_string(), shared));
        }
    });
    let r = gc_at(&root, &run, &rt, Some(me));
    no_point();
    assert_eq!(
        *probed.borrow(),
        [("validated".to_string(), false), ("aside".to_string(), false), ("removed".to_string(), false)],
        "a use could begin while gc was deleting the build: {r:?}"
    );
    assert!(!old.exists(), "premise: it was collected: {r:?}");
    let _ = std::fs::remove_dir_all(&base);
}

/// Astra 9: a use that opened the build's lock just before a collection
/// removed the build — and the build was installed again meanwhile — holds
/// the NEW build's lock, not the dead one's: a later gc keeps it, however
/// old its mark.
#[test]
fn a_use_racing_a_collection_holds_the_reinstalled_build() {
    let (base, root, run, rt) = layout("reinst");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    let (root2, run2, rt2, me2) = (root.clone(), run.clone(), rt.clone(), me.clone());
    sys::TEST_BUILD_LOCK_OPENED.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            // (The use's open made the directory young: dated old again.)
            age(&rt2.join("cccccccccccc"), 3600);
            let r = gc_at(&root2, &run2, &rt2, Some(me2));
            assert_eq!(r.removed, ["cccccccccccc"], "premise: collected between the use's open and its lock");
            // ...and installed again (an upload) before the use locks.
            build(&rt2, "cccccccccccc", 200);
        }))
    });
    let u = sys::hold_build_at(&old, &rt);
    assert!(u.is_some(), "the use holds the build installed again");
    // Its mark old and its directory old: only the hold can protect it.
    age(&old, 200 * 86_400);
    age(old.parent().unwrap(), 3600);
    let r = gc_at(&root, &run, &rt, Some(me));
    assert!(old.exists(), "the reinstalled build in use is kept: {r:?}");
    assert!(kept_why(&r, "cccccccccccc").is_some_and(|w| w.contains("in use")), "{r:?}");
    drop(u);
    let _ = std::fs::remove_dir_all(&base);
}

/// Astra 9: an upload that renames a fresh binary into a build's place
/// after gc re-read everything is never the binary deleted.
#[test]
fn an_upload_landing_during_the_collection_is_never_deleted() {
    let (base, root, run, rt) = layout("upload");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _newer = build(&rt, "bbbbbbbbbbbb", 100);
    let old = build(&rt, "cccccccccccc", 200);
    at_point("validated", move |p| {
        let tmp = p.join(".up.R10aaa");
        std::fs::write(&tmp, b"uploaded").unwrap();
        std::fs::rename(&tmp, p.join("pulse-hold")).unwrap();
    });
    let r = gc_at(&root, &run, &rt, Some(me));
    no_point();
    assert_eq!(std::fs::read(&old).ok().as_deref(), Some(&b"uploaded"[..]), "the uploaded binary is in place: {r:?}");
    assert!(kept_why(&r, "cccccccccccc").is_some_and(|w| w.contains("upload")), "{r:?}");
    let _ = std::fs::remove_dir_all(&base);
}

/// Neon 2 N9-5: a mark from a clock ahead of ours (NFS) is RECENT. R9 read a
/// future mtime as "not recent": with another recent build in the home, gc
/// deleted a build another machine had just used.
#[test]
fn a_future_mark_is_a_recent_use() {
    let (base, root, run, rt) = layout("future");
    let me = build(&rt, "aaaaaaaaaaaa", 0);
    let _recent = build(&rt, "bbbbbbbbbbbb", 1);
    let ahead = build(&rt, "cccccccccccc", 0);
    age(&ahead, -2 * 86_400);
    assert!(recently_used(&ahead), "a mark in the future is recent");
    assert!(!recently_used(&rt.join("none").join("pulse-hold")), "no binary: not used");
    let r = gc_at(&root, &run, &rt, Some(me));
    assert!(ahead.exists(), "a build marked by a clock ahead is kept: {r:?}");
    assert_eq!(kept_why(&r, "cccccccccccc").as_deref(), Some("used within 30 days"));
    let _ = std::fs::remove_dir_all(&base);
}

/// Opus B R9-4: when no build is collected because a session cannot be
/// attributed, gc SAYS so, naming the machine directory and the session —
/// for a socket without a sidecar, a sidecar without a build, and (Astra 9)
/// a sidecar whose build is twelve hex digits and then anything else: not
/// a full identity, so not a build. (Each session is live — a listening
/// socket — or the sweep before the build phase would remove it.) Control:
/// attributable — collected.
#[test]
fn gc_says_why_it_collected_no_build() {
    let id = "e0000000-0000-0000-0000-0000000000e9";
    for (case, sidecar, socket, want) in [
        ("socket only", None, true, "has a socket and no sidecar"),
        ("no build", Some(String::new()), true, "names no build identity"),
        ("twelve hex then junk", Some(format!("cccccccccccc{}", "z".repeat(52))), true, "names no build identity"),
        ("twelve hex only", Some("cccccccccccc".to_string()), true, "names no build identity"),
        ("control", Some(format!("dddddddddddd{}", "0".repeat(52))), false, ""),
    ] {
        let (base, root, run, rt) = layout(&format!("why{}", case.len()));
        let me = build(&rt, "aaaaaaaaaaaa", 0);
        let _newer = build(&rt, "bbbbbbbbbbbb", 100);
        let old = build(&rt, "cccccccccccc", 200);
        if let Some(b) = &sidecar {
            std::fs::write(run.join(format!("{id}.json")), format!(r#"{{"pid":1,"build":"{b}"}}"#)).unwrap();
        }
        let _l = socket.then(|| std::os::unix::net::UnixListener::bind(run.join(format!("{id}.sock"))).unwrap());
        let r = gc_at(&root, &run, &rt, Some(me));
        if case == "control" {
            assert_eq!(r.no_builds, None, "control: {r:?}");
            assert!(!old.exists(), "control: an attributable home is collected: {r:?}");
        } else {
            let why = r.no_builds.clone().unwrap_or_else(|| panic!("{case}: gc must say why it collected no build: {r:?}"));
            assert!(why.contains("an unattributable session in run/m1") && why.contains(id) && why.contains(want), "{case}: {why}");
            assert!(old.exists() && r.removed.is_empty(), "{case}: nothing collected: {r:?}");
            assert!(live_builds(&root).is_err(), "{case}: no build is known unused");
        }
        let _ = std::fs::remove_dir_all(&base);
    }
    let (base, root, run, rt) = layout("noself");
    let r = gc_at(&root, &run, &rt, None);
    assert!(r.no_builds.is_some_and(|w| w.contains("own path")), "no known self: said");
    let _ = std::fs::remove_dir_all(&base);
}

/// The use path itself: only an installed build (`rt/<h12>/pulse-hold`) is
/// held, and holding it MARKS it used (its mtime is now) and leaves its
/// lock in its directory. Anything else is not touched.
#[test]
fn holding_a_build_marks_it_used() {
    let (base, _root, _run, rt) = layout("hold");
    let bin = build(&rt, "cccccccccccc", 200);
    assert!(!recently_used(&bin), "premise: an old mark");
    let u = sys::hold_build_at(&bin, &rt).expect("an installed build is held");
    assert!(recently_used(&bin), "held ⇒ marked used now");
    assert!(bin.with_file_name(sys::BUILD_LOCK).is_file(), "its lock is in its directory");
    drop(u);
    let stray = base.join("elsewhere").join("pulse-hold");
    std::fs::create_dir_all(stray.parent().unwrap()).unwrap();
    std::fs::write(&stray, b"x").unwrap();
    age(&stray, 200 * 86_400);
    assert!(sys::hold_build_at(&stray, &rt).is_none(), "not an installed build: not held");
    assert!(!recently_used(&stray) && !stray.with_file_name(sys::BUILD_LOCK).exists(), "and not touched");
    let _ = std::fs::remove_dir_all(&base);
}
