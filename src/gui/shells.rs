//! Shell catalog for the launcher palette (P6 §9): enumerators that turn the
//! machine's installed shells into `ShellChoice` rows. Enumeration happens on
//! dialog open only (registry read + one ssh-config file read; never a
//! process spawn, never polled — P6 inv. 7/D16: `wsl -l` emits localized
//! UTF-16LE and costs a wsl.exe launch; the Lxss registry is structured,
//! instant, and works while WSL is stopped).

use std::path::{Path, PathBuf};

use super::launcher::ShellChoice;

/// One installed WSL distribution, from the Lxss registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslDistro {
    pub name: String,
    pub is_default: bool,
}

/// Raw per-distro registry values, decoupled from winreg for fixture tests
/// (§12 U5): (DistributionName, State) per Lxss subkey.
type LxssEntry = (Option<String>, Option<u32>);

/// Pure classification of Lxss registry data: keep State==1 (installed;
/// installing/uninstalling are transient), skip Docker Desktop's utility
/// distros (busybox worlds without bash — a shell row for them would only
/// ever produce a fast-exit warning), flag the default. `default_guid` is the
/// Lxss root's DefaultDistribution value; `entries` carry their subkey GUID.
fn distros_from(entries: &[(String, LxssEntry)], default_guid: Option<&str>) -> Vec<WslDistro> {
    let mut out = Vec::new();
    for (guid, (name, state)) in entries {
        let Some(name) = name else { continue };
        if state.unwrap_or(0) != 1 {
            continue;
        }
        if name.to_ascii_lowercase().starts_with("docker-desktop") {
            continue;
        }
        out.push(WslDistro {
            name: name.clone(),
            is_default: default_guid.is_some_and(|d| d.eq_ignore_ascii_case(guid)),
        });
    }
    // Default distro first (the row a user most likely wants sits on top of
    // the WSL cluster), then by name — registry subkeys are GUIDs, so
    // "registry order" was effectively random from machine to machine.
    out.sort_by(|a, b| {
        (!a.is_default)
            .cmp(&!b.is_default)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    out
}

/// Installed WSL distros from HKCU\...\Lxss. Registry absent (WSL never
/// installed) ⇒ empty — no WSL rows, no error chrome.
pub fn wsl_distros() -> Vec<WslDistro> {
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    let Ok(lxss) = hkcu.open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Lxss") else {
        return Vec::new();
    };
    let default_guid: Option<String> = lxss.get_value("DefaultDistribution").ok();
    let mut entries: Vec<(String, LxssEntry)> = Vec::new();
    for key in lxss.enum_keys().flatten() {
        let Ok(sub) = lxss.open_subkey(&key) else { continue };
        let name: Option<String> = sub.get_value("DistributionName").ok();
        let state: Option<u32> = sub.get_value("State").ok();
        entries.push((key, (name, state)));
    }
    distros_from(&entries, default_guid.as_deref())
}

/// Pure ssh-config Host extraction (P6c §9/D16, fixture-tested §12 U5):
/// `Host` lines contribute each pattern token that is a CONCRETE host —
/// wildcard/negated patterns (`*?!`) are config machinery, not launchable
/// destinations. `Match` blocks and every other keyword are ignored. One
/// level of `Include` is expanded through `read_include` (paths resolve
/// relative to ~/.ssh; nested Includes inside included files are NOT
/// followed — one level per spec). Order preserved, first occurrence wins.
fn hosts_from_config(
    text: &str,
    read_include: &mut dyn FnMut(&str) -> Vec<String>,
    depth: u32,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Keyword arguments split on whitespace or '=' (ssh_config grammar;
        // "Key = value" leaves a dangling '=' in the remainder — strip it).
        let (kw, rest) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, r)) => (k, r.trim().trim_start_matches('=').trim()),
            None => continue,
        };
        if kw.eq_ignore_ascii_case("host") {
            // A trailing `# comment` ends the pattern list ('#' can never
            // start a host name): `Host devbox # prod box` used to yield
            // "#", "prod" and "box" rows.
            for tok in config_args(rest) {
                // A quoted pattern with a space in it is no destination
                // ssh could be handed.
                if tok.is_empty() || tok.contains(['*', '?', '!']) || tok.contains(char::is_whitespace) {
                    continue;
                }
                if !out.contains(&tok) {
                    out.push(tok);
                }
            }
        } else if kw.eq_ignore_ascii_case("include") && depth == 0 {
            for inc in config_args(rest) {
                for body in read_include(&inc) {
                    for h in hosts_from_config(&body, &mut |_| Vec::new(), 1) {
                        if !out.contains(&h) {
                            out.push(h);
                        }
                    }
                }
            }
        }
    }
    out
}

/// An ssh_config argument list: whitespace-separated, `"…"` keeps a value
/// with spaces whole (OpenSSH's own argv rule — `Include "C:\Users\John
/// Doe\.ssh\work.conf"` used to split into two broken paths), and an
/// unquoted `#` word ends the list (a trailing comment).
fn config_args(rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_tok = false;
    let mut quoted = false;
    for c in rest.chars() {
        if quoted {
            if c == '"' {
                quoted = false;
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            quoted = true;
            in_tok = true;
        } else if c.is_whitespace() {
            if in_tok {
                out.push(std::mem::take(&mut cur));
                in_tok = false;
            }
        } else if c == '#' && !in_tok {
            return out;
        } else {
            cur.push(c);
            in_tok = true;
        }
    }
    if in_tok {
        out.push(cur);
    }
    out
}

/// Resolve one `Include` value against ~/.ssh: absolute paths verbatim,
/// relative ones under the ssh dir; a single trailing `*` component globs via
/// one read_dir (the common `Include config.d/*` shape). Unreadable ⇒ empty.
fn read_include_files(ssh_dir: &Path, value: &str) -> Vec<String> {
    let files = match include_target(ssh_dir, value) {
        IncludeTarget::File(p) => vec![p],
        IncludeTarget::Glob { dir, prefix, suffix } => {
            let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.path())
                        .filter(|f| {
                            f.is_file()
                                && f.file_name().is_some_and(|n| {
                                    glob_name_matches(&n.to_string_lossy(), &prefix, &suffix)
                                })
                        })
                        .collect()
                })
                .unwrap_or_default();
            files.sort();
            files
        }
        IncludeTarget::Skip => Vec::new(),
    };
    files
        .into_iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect()
}

/// Where one `Include` value points (pure, fixture-tested).
#[derive(Debug, PartialEq, Eq)]
enum IncludeTarget {
    File(PathBuf),
    /// Every file in `dir` whose name is `prefix` + anything + `suffix` (ONE
    /// `*` in the last component: `config.d/*` is the whole directory,
    /// `conf.d/*.conf` its `.conf` files, `conf.d/work-*` a prefix). The
    /// `*.conf` shape used to be skipped outright, so every host in those
    /// files was missing from the launcher.
    Glob { dir: PathBuf, prefix: String, suffix: String },
    /// Richer glob shapes: not followed.
    Skip,
}

/// Does a file name match a one-`*` pattern `prefix*suffix`?
fn glob_name_matches(name: &str, prefix: &str, suffix: &str) -> bool {
    name.len() >= prefix.len() + suffix.len() && name.starts_with(prefix) && name.ends_with(suffix)
}

/// Resolve an `Include` value: `~/` (or `~\`) against the home dir (the
/// parent of `ssh_dir`), other relative paths under `ssh_dir`, absolute
/// paths verbatim. Fixes two misses: `Include config.d/*` scanned ~/.ssh for
/// files NAMED "config.d*" (a trailing-separator path's parent is its
/// grandparent), and `Include ~/.ssh/…` resolved under ~/.ssh/~.
fn include_target(ssh_dir: &Path, value: &str) -> IncludeTarget {
    let home_rel = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"));
    let base = match home_rel {
        Some(rest) => ssh_dir.parent().unwrap_or(ssh_dir).join(rest),
        None if Path::new(value).is_absolute() => PathBuf::from(value),
        None => ssh_dir.join(value),
    };
    let s = base.to_string_lossy().into_owned();
    if !s.contains(['*', '?']) {
        return IncludeTarget::File(base);
    }
    // Only the LAST component may carry a wildcard, and only one `*`.
    let cut = s.rfind(['/', '\\']).map_or(0, |i| i + 1);
    let (dir, name) = s.split_at(cut);
    if dir.contains(['*', '?']) || name.contains('?') || name.matches('*').count() != 1 {
        return IncludeTarget::Skip;
    }
    let (prefix, suffix) = name.split_once('*').unwrap_or((name, ""));
    IncludeTarget::Glob {
        dir: PathBuf::from(dir),
        prefix: prefix.to_string(),
        suffix: suffix.to_string(),
    }
}

/// Concrete hosts from %USERPROFILE%\.ssh\config (+ one Include level).
/// Missing file ⇒ empty — the launcher still offers the freeform "ssh to…"
/// row.
pub fn ssh_hosts() -> Vec<String> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let ssh_dir = home.join(".ssh");
    let Ok(text) = std::fs::read_to_string(ssh_dir.join("config")) else {
        return Vec::new();
    };
    hosts_from_config(&text, &mut |v| read_include_files(&ssh_dir, v), 0)
}

/// Is `pwsh.exe` resolvable through `path_var` — the same lookup the spawn
/// of a "pwsh" terminal relies on? `exists` is injected for fixture tests;
/// the app passes `symlink_metadata` so the Store install's app-execution
/// alias (a reparse point that `is_file` cannot follow) counts.
fn pwsh_on_path(path_var: &std::ffi::OsStr, exists: &dyn Fn(&Path) -> bool) -> bool {
    std::env::split_paths(path_var).any(|d| !d.as_os_str().is_empty() && exists(&d.join("pwsh.exe")))
}

/// The launcher's SHELLS section (P6a/P6c): PowerShell + cmd (the pre-P6
/// set), PowerShell 7 when `pwsh.exe` is on PATH (a first-class hooked
/// shell the launcher could create but never offered — Custom would spawn it
/// hookless), one row per installed WSL distro, then one row per concrete
/// ~/.ssh/config host. Called at launcher open (a PATH walk of `is-there`
/// checks, never a spawn), cached for the palette's lifetime by
/// LauncherState.
pub fn shell_choices() -> Vec<ShellChoice> {
    let mut out = vec![
        ShellChoice {
            kind_tag: "powershell".into(),
            label: "PowerShell".into(),
            detail: String::new(),
        },
        ShellChoice {
            kind_tag: "cmd".into(),
            label: "cmd".into(),
            // cmd's PROMPT hooks carry no exec and cannot render ERRORLEVEL
            // (records show duration + cwd, never exit codes) — r3-07: that
            // is implementation detail, not a launcher row's business.
            detail: "Command Prompt".into(),
        },
    ];
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    if pwsh_on_path(&path_var, &|p: &Path| p.symlink_metadata().is_ok()) {
        out.push(ShellChoice {
            kind_tag: "pwsh".into(),
            label: "PowerShell 7".into(),
            detail: String::new(),
        });
    }
    for d in wsl_distros() {
        out.push(ShellChoice {
            kind_tag: format!("wsl:{}", d.name),
            label: format!("{} (WSL)", d.name),
            detail: if d.is_default {
                "default distro".into()
            } else {
                String::new()
            },
        });
    }
    for h in ssh_hosts() {
        out.push(ShellChoice {
            kind_tag: format!("ssh:{h}"),
            label: format!("{h} (ssh)"),
            detail: "~/.ssh/config".into(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(guid: &str, name: Option<&str>, state: Option<u32>) -> (String, LxssEntry) {
        (guid.to_string(), (name.map(String::from), state))
    }

    /// U5: the Lxss fixture — State gate, docker-desktop skip, default flag
    /// (GUID compared case-insensitively), default-first ordering, and
    /// tolerance for value-less subkeys.
    #[test]
    fn lxss_fixture_classification() {
        let entries = vec![
            e("{AAA}", Some("docker-desktop"), Some(1)),
            e("{BBB}", Some("Ubuntu-24.04"), Some(1)),
            e("{CCC}", Some("Debian"), Some(3)), // installing — skipped
            e("{DDD}", Some("Ubuntu"), Some(1)),
            e("{EEE}", None, Some(1)),   // value-less subkey — skipped
            e("{FFF}", Some("docker-desktop-data"), Some(1)),
        ];
        let got = distros_from(&entries, Some("{bbb}"));
        assert_eq!(
            got,
            vec![
                WslDistro { name: "Ubuntu-24.04".into(), is_default: true },
                WslDistro { name: "Ubuntu".into(), is_default: false },
            ]
        );
        // No default value ⇒ nothing flagged; registry absent ⇒ empty.
        let got = distros_from(&entries, None);
        assert!(got.iter().all(|d| !d.is_default));
        assert!(distros_from(&[], Some("{BBB}")).is_empty());
    }

    #[test]
    fn shell_choices_always_lead_with_the_degraded_set() {
        // Environment-shaped beyond the first two rows; the invariant is the
        // stable prefix + the wsl:/ssh: tag grammar for whatever follows
        // (wsl cluster first, then the ssh-config hosts).
        let rows = shell_choices();
        assert_eq!(rows[0].kind_tag, "powershell");
        assert_eq!(rows[1].kind_tag, "cmd");
        // PowerShell 7 rides right after the fixed pair when it is on PATH.
        let rest = if rows.get(2).is_some_and(|r| r.kind_tag == "pwsh") {
            assert_eq!(rows[2].label, "PowerShell 7");
            &rows[3..]
        } else {
            &rows[2..]
        };
        let mut seen_ssh = false;
        for r in rest {
            if r.kind_tag.starts_with("ssh:") {
                seen_ssh = true;
                assert!(r.label.ends_with(" (ssh)"));
                continue;
            }
            assert!(r.kind_tag.starts_with("wsl:"), "unexpected row {:?}", r.kind_tag);
            assert!(r.label.ends_with(" (WSL)"));
            assert!(!seen_ssh, "wsl rows must precede ssh rows");
        }
    }

    /// U5 (ssh half): the config fixture — Host token extraction, wildcard/
    /// negation skips, `=` separators, quoted tokens, Match/other keywords
    /// ignored, one Include level (nested Includes not followed), dedupe +
    /// order preservation.
    #[test]
    fn ssh_config_fixture_classification() {
        let cfg = r#"
# comment
Host devbox
  HostName devbox.internal
  User alice

Host *.internal ??-probe !prod-*
Host staging prod "web-01"
Match host devbox
  Port 2222
Host=edgebox
Include extra.conf nested.conf
"#;
        let mut reads: Vec<String> = Vec::new();
        let mut inc = |v: &str| -> Vec<String> {
            reads.push(v.to_string());
            match v {
                "extra.conf" => vec!["Host bastion devbox\nInclude deeper.conf\n".to_string()],
                "nested.conf" => vec!["Host tunnel-*\nHost edge\n".to_string()],
                _ => Vec::new(),
            }
        };
        let hosts = hosts_from_config(cfg, &mut inc, 0);
        assert_eq!(
            hosts,
            vec!["devbox", "staging", "prod", "web-01", "edgebox", "bastion", "edge"]
        );
        // One Include level only: deeper.conf was never requested.
        assert_eq!(reads, vec!["extra.conf", "nested.conf"]);
        // Missing config shape: no rows, no error.
        assert!(hosts_from_config("", &mut |_| Vec::new(), 0).is_empty());
    }

    /// Polish: a trailing `# comment` on a Host (or Include) line is not a
    /// list of hosts.
    #[test]
    fn ssh_config_trailing_comments_are_not_hosts() {
        let cfg = "Host devbox web-01 # prod boxes\nHost #disabled\nInclude extra.conf # more\n";
        let mut reads: Vec<String> = Vec::new();
        let mut inc = |v: &str| -> Vec<String> {
            reads.push(v.to_string());
            vec!["Host bastion\n".to_string()]
        };
        let hosts = hosts_from_config(cfg, &mut inc, 0);
        assert_eq!(hosts, vec!["devbox", "web-01", "bastion"]);
        assert_eq!(reads, vec!["extra.conf"], "'#' and 'more' are not files");
    }

    /// Polish: `Include config.d/*` globs INSIDE config.d (it used to scan
    /// ~/.ssh for files named "config.d*"), `~/` resolves against home, a
    /// file-prefix glob keeps its prefix, richer globs are skipped.
    #[test]
    fn include_targets_resolve() {
        let ssh = Path::new("C:\\Users\\a\\.ssh");
        assert_eq!(
            include_target(ssh, "config.d/*"),
            IncludeTarget::Glob {
                dir: PathBuf::from("C:\\Users\\a\\.ssh\\config.d/"),
                prefix: String::new(),
                suffix: String::new()
            }
        );
        assert_eq!(
            include_target(ssh, "~/.ssh/config.d/*"),
            IncludeTarget::Glob {
                dir: PathBuf::from("C:\\Users\\a\\.ssh/config.d/"),
                prefix: String::new(),
                suffix: String::new()
            }
        );
        assert_eq!(
            include_target(ssh, "conf.d/work-*"),
            IncludeTarget::Glob {
                dir: PathBuf::from("C:\\Users\\a\\.ssh\\conf.d"),
                prefix: "work-".into(),
                suffix: String::new()
            }
        );
        assert_eq!(
            include_target(ssh, "~\\extra.conf"),
            IncludeTarget::File(PathBuf::from("C:\\Users\\a\\extra.conf"))
        );
        assert_eq!(
            include_target(ssh, "extra.conf"),
            IncludeTarget::File(PathBuf::from("C:\\Users\\a\\.ssh\\extra.conf"))
        );
        assert_eq!(
            include_target(ssh, "D:\\cfg\\ssh.conf"),
            IncludeTarget::File(PathBuf::from("D:\\cfg\\ssh.conf"))
        );
        assert_eq!(include_target(ssh, "a*/b*"), IncludeTarget::Skip);
        assert_eq!(include_target(ssh, "c?nf"), IncludeTarget::Skip);
    }

    /// r2-09: `Include conf.d/*.conf` — the shape most generated configs use
    /// — was skipped as a "richer glob", so none of those hosts reached the
    /// launcher. One `*` anywhere in the last component now globs.
    #[test]
    fn include_globs_with_a_suffix_are_followed() {
        let ssh = Path::new("C:\\Users\\a\\.ssh");
        assert_eq!(
            include_target(ssh, "conf.d/*.conf"),
            IncludeTarget::Glob {
                dir: PathBuf::from("C:\\Users\\a\\.ssh\\conf.d"),
                prefix: String::new(),
                suffix: ".conf".into()
            }
        );
        assert_eq!(
            include_target(ssh, "~/.ssh/hosts-*.cfg"),
            IncludeTarget::Glob {
                dir: PathBuf::from("C:\\Users\\a\\.ssh"),
                prefix: "hosts-".into(),
                suffix: ".cfg".into()
            }
        );
        assert_eq!(include_target(ssh, "conf.d/*.*"), IncludeTarget::Skip, "two stars");
        assert!(glob_name_matches("work.conf", "", ".conf"));
        assert!(!glob_name_matches("work.conf.bak", "", ".conf"));
        assert!(!glob_name_matches("ab", "ab", "b"), "prefix and suffix may not overlap");

        // End to end over a real directory.
        let dir = std::env::temp_dir().join(format!("pulse_r2_09_inc_{}", std::process::id()));
        let confd = dir.join("conf.d");
        std::fs::create_dir_all(&confd).unwrap();
        std::fs::write(confd.join("a.conf"), "Host alpha\n").unwrap();
        std::fs::write(confd.join("b.conf"), "Host beta\n").unwrap();
        std::fs::write(confd.join("notes.txt"), "Host not-a-host\n").unwrap();
        let mut inc = |v: &str| read_include_files(&dir, v);
        let hosts = hosts_from_config("Include conf.d/*.conf\n", &mut inc, 0);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(hosts, vec!["alpha", "beta"]);
    }

    /// r2-09 (Neon #5): a quoted Include path with a space stays ONE path;
    /// a quoted Host pattern with a space is no destination.
    #[test]
    fn config_arguments_honour_quotes() {
        assert_eq!(
            config_args(r#""C:\Users\John Doe\.ssh\work.conf" extra.conf # c"#),
            vec![r"C:\Users\John Doe\.ssh\work.conf", "extra.conf"]
        );
        assert_eq!(config_args("a#b c"), vec!["a#b", "c"], "# inside a word is not a comment");
        assert_eq!(config_args(r#""" x"#), vec!["", "x"]);
        let mut reads: Vec<String> = Vec::new();
        let mut inc = |v: &str| -> Vec<String> {
            reads.push(v.to_string());
            Vec::new()
        };
        let cfg = "Include \"C:\\Users\\John Doe\\.ssh\\work.conf\"\nHost \"two words\" box\n";
        assert_eq!(hosts_from_config(cfg, &mut inc, 0), vec!["box"]);
        assert_eq!(reads, vec![r"C:\Users\John Doe\.ssh\work.conf"]);
    }

    /// Polish: PowerShell 7 is offered exactly when `pwsh.exe` resolves on
    /// PATH (empty PATH entries never probe the CWD).
    #[test]
    fn pwsh_detection_walks_path() {
        let path = std::env::join_paths(["C:\\Windows", "C:\\Program Files\\PowerShell\\7"]).unwrap();
        let yes = |p: &Path| p == Path::new("C:\\Program Files\\PowerShell\\7\\pwsh.exe");
        assert!(pwsh_on_path(&path, &yes));
        assert!(!pwsh_on_path(&path, &|_| false));
        let probed = std::cell::RefCell::new(Vec::new());
        let rec = |p: &Path| {
            probed.borrow_mut().push(p.to_path_buf());
            false
        };
        assert!(!pwsh_on_path(std::ffi::OsStr::new(";C:\\x;"), &rec));
        assert_eq!(*probed.borrow(), vec![PathBuf::from("C:\\x\\pwsh.exe")]);
    }

    /// Polish: after the default distro, the WSL rows are name-ordered —
    /// stable across machines instead of following GUID subkey order.
    #[test]
    fn wsl_rows_sort_by_name_after_the_default() {
        let entries = vec![
            e("{111}", Some("zeta"), Some(1)),
            e("{222}", Some("Alpine"), Some(1)),
            e("{333}", Some("Ubuntu"), Some(1)),
            e("{444}", Some("debian"), Some(1)),
        ];
        let names: Vec<String> = distros_from(&entries, Some("{333}"))
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, vec!["Ubuntu", "Alpine", "debian", "zeta"]);
    }
}
