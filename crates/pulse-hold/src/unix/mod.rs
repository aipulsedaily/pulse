//! Linux side of `pulse-hold`: the holder process, the attach client and the
//! side-lane commands.
//!
//! Subcommands:
//!   attach --id <id> [--create] [--since <inst>:<mark>] [--size CxR]
//!          [--reap-days N] [--ring-mb N] [--pipe] -- <cmd…>
//!                    (env PULSE_HTOK = this connection's holder token)
//!   ls                every session, one JSON line each (stale ones gc'd)
//!   kill --id <id> [--inst <inst>]
//!                     end a session (closes its PTY: hangs up everything) —
//!                     with --inst, only while it runs that instance
//!   gc                stale sessions + old content-addressed versions
//!   self-check <sha>  verify this binary + `~/.pulse` (delivery uses it)
//!   publish <dir>     an upload renames itself into place (under the publish lock)
//!   version | logind | screen --id <id> | render <file> <cols> <rows>

mod attach;
mod ctl;
mod holder;
mod logind;
mod pipe;
mod sys;
#[cfg(test)]
mod r10_a_tests;
#[cfg(test)]
mod r11_a_tests;
#[cfg(test)]
mod r12_a_tests;
#[cfg(test)]
mod r13_a_tests;
#[cfg(test)]
mod r14_a_tests;
#[cfg(test)]
mod r15_a_tests;
#[cfg(test)]
mod r16_a_tests;

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let sub = args.get(1).map(String::as_str).unwrap_or("");
    let rest = &args[2.min(args.len())..];
    let flag = |k: &str| rest.iter().position(|a| a == k).and_then(|i| rest.get(i + 1)).cloned();
    match sub {
        "attach" => attach::cmd_attach(rest),
        "ls" => ctl::cmd_ls(),
        "kill" => ctl::cmd_kill(&flag("--id").unwrap_or_default(), flag("--inst").as_deref()),
        "gc" => ctl::cmd_gc(),
        "screen" => ctl::cmd_screen(&flag("--id").unwrap_or_default()),
        "self-check" => ctl::cmd_self_check(rest.first().map(String::as_str).unwrap_or("")),
        "publish" => ctl::cmd_publish(rest),
        "version" | "--version" => ctl::cmd_version(),
        "logind" => ctl::cmd_logind(),
        "render" => ctl::cmd_render(rest),
        "__hold" => ctl::cmd_hold(rest),
        _ => {
            eprintln!("usage: pulse-hold attach|ls|kill|gc|self-check|publish|version|logind|screen|render");
            2
        }
    }
}

/// TEST ONLY (R14 integration): a spawn copies this test process's whole
/// descriptor table into the child until its `exec`. For that instant a
/// CONCURRENT test's `flock`ed lock file, or a listener it dropped, outlives
/// its own close — the same test-process artifact R11 removed from the kill
/// test (`ctl::reaped_pid`). R13/R14 added child-process tests (`in_child`),
/// and `r14_a_tests::a_held_reservation_is_never_unlinked` then failed under
/// a parallel run (its freed reservation still held). Tests whose verdict
/// rests on a descriptor's LAST close hold `fd_quiet()` (shared) for their
/// span; every child spawn of the test binary runs inside `spawning()`
/// (exclusive; `Command::spawn` returns only after the child's exec), so the
/// two never overlap. Deterministic, no timing.
#[cfg(test)]
pub(crate) mod test_quiet {
    static SPAWN_QUIET: std::sync::RwLock<()> = std::sync::RwLock::new(());

    pub(crate) fn fd_quiet() -> std::sync::RwLockReadGuard<'static, ()> {
        SPAWN_QUIET.read().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn spawning<R>(f: impl FnOnce() -> R) -> R {
        let _g = SPAWN_QUIET.write().unwrap_or_else(|e| e.into_inner());
        f()
    }
}
