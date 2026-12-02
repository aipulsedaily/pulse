//! systemd-logind survival check.
//!
//! With `KillUserProcesses=yes`, logind kills every process of a login
//! session's scope when the session ends — which is exactly what an ssh
//! disconnect is. A holder double-forked out of the ssh session is still in
//! that scope. Two honest outcomes:
//!   - linger ON: re-launch the holder in a transient `systemd-run --user
//!     --scope` unit, which belongs to the user's manager (kept alive by
//!     linger) instead of the session — it survives;
//!   - linger OFF: nothing unprivileged can keep it alive. The verdict
//!     `killed-on-logout` reaches Pulse in `hattach`, which explains it once
//!     and shows the exact command (`loginctl enable-linger $USER`). Pulse
//!     never runs it.
//!
//! Without systemd (or with the default `KillUserProcesses=no`) there is
//! nothing to do.

use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Verdict {
    /// "" (no systemd/logind), "ok", "linger", "killed-on-logout"; the
    /// attach client reports "scope-failed" when linger is on but the scope
    /// could not be registered.
    pub verdict: String,
    /// Launch the holder inside a user scope.
    pub use_scope: bool,
}

fn user_name() -> String {
    if let Ok(u) = std::env::var("USER").or_else(|_| std::env::var("LOGNAME")) {
        if !u.is_empty() {
            return u;
        }
    }
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        if pw.is_null() || (*pw).pw_name.is_null() {
            return String::new();
        }
        std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
    }
}

/// `KillUserProcesses` from logind itself, else from its config files.
fn kill_user_processes() -> Option<bool> {
    let out = Command::new("busctl")
        .args([
            "get-property",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "KillUserProcesses",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            let s = String::from_utf8_lossy(&o.stdout);
            return parse_busctl_bool(&s);
        }
    }
    // Config fallback, with systemd's own precedence: the main file, then
    // every drop-in ordered by FILE NAME across the directories, where a
    // name in /etc masks the same name in /run, which masks /usr/lib.
    let mut val = None;
    let mut files = vec!["/etc/systemd/logind.conf".to_string()];
    let mut by_name: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for dir in ["/usr/lib/systemd/logind.conf.d", "/run/systemd/logind.conf.d", "/etc/systemd/logind.conf.d"] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.ends_with(".conf") {
                    by_name.insert(name, e.path().to_string_lossy().into_owned());
                }
            }
        }
    }
    files.extend(by_name.into_values());
    for f in files {
        if let Ok(text) = std::fs::read_to_string(&f) {
            if let Some(v) = parse_conf(&text) {
                val = Some(v);
            }
        }
    }
    val
}

pub fn parse_busctl_bool(s: &str) -> Option<bool> {
    let mut it = s.split_whitespace();
    if it.next()? != "b" {
        return None;
    }
    match it.next()? {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

pub fn parse_conf(text: &str) -> Option<bool> {
    let mut v = None;
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        if let Some(rest) = l.strip_prefix("KillUserProcesses") {
            let val = rest.trim_start().strip_prefix('=').map(|s| s.trim().to_ascii_lowercase());
            v = match val.as_deref() {
                Some("yes" | "true" | "1" | "on") => Some(true),
                Some("no" | "false" | "0" | "off") => Some(false),
                _ => v,
            };
        }
    }
    v
}

#[cfg(test)]
thread_local! {
    /// TEST ONLY: the verdict this thread's `verdict()` returns (the scope
    /// path on a rig with no systemd: a local `systemd-run` stand-in).
    pub(super) static TEST_VERDICT: std::cell::RefCell<Option<Verdict>> = const { std::cell::RefCell::new(None) };
}

pub fn verdict() -> Verdict {
    #[cfg(test)]
    if let Some(v) = TEST_VERDICT.with(|t| t.borrow().clone()) {
        return v;
    }
    if std::env::var_os("PULSE_HOLD_NO_LOGIND").is_some() || !Path::new("/run/systemd/system").is_dir() {
        return Verdict::default();
    }
    match kill_user_processes() {
        Some(true) => {
            let user = user_name();
            let linger = !user.is_empty() && Path::new("/var/lib/systemd/linger").join(&user).exists();
            if linger {
                let have = Command::new("systemd-run")
                    .arg("--version")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                // Linger without systemd-run: the holder cannot leave the
                // login session's scope, so logout may still end it.
                Verdict {
                    verdict: if have { "linger" } else { "scope-failed" }.into(),
                    use_scope: have,
                }
            } else {
                Verdict {
                    verdict: "killed-on-logout".into(),
                    use_scope: false,
                }
            }
        }
        Some(false) => Verdict {
            verdict: "ok".into(),
            use_scope: false,
        },
        None => Verdict::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busctl_and_conf_parsing() {
        assert_eq!(parse_busctl_bool("b true\n"), Some(true));
        assert_eq!(parse_busctl_bool("b false"), Some(false));
        assert_eq!(parse_busctl_bool("s x"), None);
        assert_eq!(parse_conf("[Login]\n#KillUserProcesses=yes\n"), None);
        assert_eq!(parse_conf("[Login]\nKillUserProcesses=yes\n"), Some(true));
        assert_eq!(parse_conf("KillUserProcesses=Yes\n"), Some(true), "values are case-insensitive");
        assert_eq!(parse_conf("KillUserProcesses=FALSE\n"), Some(false));
        assert_eq!(parse_conf("KillUserProcesses = no\nKillUserProcesses=yes"), Some(true));
    }
}
