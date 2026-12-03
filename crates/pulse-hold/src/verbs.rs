//! The holder's in-band protocol toward Pulse: a handful of OSC 7717 verbs
//! under a per-connection holder token (`htok`), using Pulse's existing hook
//! grammar `ESC ] 7717 ; <htok> ; <verb> ; <hex(json)> BEL`.
//!
//! Keeping the surface this small is what makes version skew easy: every
//! payload is JSON whose fields are only ever APPENDED, and Pulse accepts any
//! holder `v >= 1` (unknown fields are ignored, missing ones default).
//!
//! The verbs:
//!   - `hauth`   — the attach client has put its tty in raw/no-echo mode and
//!     waits for the per-session secret line (`SECRET_PREFIX` + hex, ended by
//!     CR or `SECRET_INERT_TRAILER`); `{"closed":1}` under the same nonce:
//!     its own wait is over, and it waits on only for the credential or
//!     Pulse's refusal line (`noauth_line`);
//!   - `hattach` — first bytes of every attach: what follows is either the
//!     fresh session's raw output (`created:true`) or the reattach image;
//!   - `hmark`   — a journal mark the local side quotes back as `--since`;
//!   - `hexit`   — the session leader exited on purpose: no reconnect;
//!   - `hkick`   — another client took the session over ("attached
//!     elsewhere"): the kicked side must not auto-reconnect;
//!   - `hnote`   — an honest one-line status (e.g. logind will kill it).

use serde::{Deserialize, Serialize};

pub const HATTACH: &str = "hattach";
pub const HMARK: &str = "hmark";
pub const HEXIT: &str = "hexit";
pub const HKICK: &str = "hkick";
pub const HAUTH: &str = "hauth";
pub const HNOTE: &str = "hnote";

/// Every verb the holder emits. Anything else under 7717 is the shell's.
pub const ALL: [&str; 6] = [HATTACH, HMARK, HEXIT, HKICK, HAUTH, HNOTE];

pub fn is_holder_verb(verb: &str) -> bool {
    ALL.contains(&verb)
}

/// What the attach client reads from its tty after `hauth`: this prefix, 64
/// lowercase hex chars (the 32-byte session secret), then CR or LF. The
/// secret only ever travels inside the encrypted ssh stream and lives in the
/// holder's RAM — never on remote disk, never in argv or the environment.
pub const SECRET_PREFIX: &str = "PULSE-SECRET:";

/// R11 (A3): the credential's inert terminator plus a second, harmless kill:
/// `^U x ^E ^U`. Pulse types the secret line (no CR) followed by these four
/// bytes in ONE write; the attach client consumes them. A shell's line
/// editor that receives the line instead erases it (never run, never in
/// history), then erases a lone `x` — its kill ring's top entry is that `x`,
/// so a plain `^Y` does not bring the secret back. The `^E` (end-of-line, a
/// motion) is load-bearing: readline APPENDS consecutive kills, and a
/// typed-ahead `x` alone did not end the chain (`^U x ^U` yanked back
/// `x<secret>` in an emacs-mode bash — measured on the rig); `^E` ends it in
/// bash's emacs and vi modes and in zsh.
pub const SECRET_INERT_TRAILER: &[u8] = b"\x15x\x05\x15";

/// R11 (A3): the refusal line — Pulse's promise that no credential follows
/// for the read that announced `nonce`: `NOAUTH_PREFIX` + the nonce the
/// `hauth` was stamped with (the argv `PULSE_HTOK`, already public), then
/// `^U`. The attach client ends its read and execs its plain-shell fallback
/// ONLY on this line (see `HAUTH_ACK`).
pub const NOAUTH_PREFIX: &str = "PULSE-NOAUTH:";

/// The refusal line for the read stamped `nonce` (without its `^U`).
pub fn noauth_line(nonce: &str) -> String {
    format!("{NOAUTH_PREFIX}{nonce}")
}

/// R11 (A3): `hauth` JSON fields. `"ack":1` — this reader never hands its
/// tty to a fallback shell until Pulse typed the refusal line
/// (`noauth_line`); a reader without it (`{}` from R9, R10's
/// `{"inert":1,..}`) is never answered: it fails closed. `"closed":1` — the
/// reader's close notice: its own wait is over; Pulse answers it with the
/// refusal line unless the credential is already on its way.
pub const HAUTH_ACK: &str = "ack";
/// See `HAUTH_ACK`.
pub const HAUTH_CLOSED: &str = "closed";

/// R16 (A10; the contract agreed with r16-b, Astra 4): the exit status of
/// an ATTACH-ONLY attach (`attach` without `--create`: Pulse's lane for a
/// session id it already knows) that PROVED no session runs under its id —
/// no socket (or nobody listening), checked under the id's creation
/// reservation (no holder starting either). Nothing was started; the rc it
/// was handed is removed. Distinct from every other end: a refusal or an
/// unprovable state is `NO_SHELL_RC` (8), a hand-off 4, a closed credential
/// read 6. Pulse may then decide on a NEW creation, under its own
/// authorization (a fresh incarnation).
pub const ATTACH_ABSENT_RC: i32 = 10;

/// R16 (A10): the `hnote` kind an attach-only attach prints, stamped with
/// its `hauth` nonce (the tty lane's in-band word), right before it exits
/// `ATTACH_ABSENT_RC`. The pipe lane says it in its REFUSED frame instead
/// (`{"reason":…,"absent":true}`).
pub const NOTE_ABSENT: &str = "absent";

/// The 7717 OSC for one holder verb.
pub fn osc(htok: &str, verb: &str, json: &str) -> Vec<u8> {
    format!("\x1b]7717;{htok};{verb};{}\x07", crate::hex(json.as_bytes())).into_bytes()
}

/// `hattach` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AttachInfo {
    /// Holder protocol generation (`crate::PROTO`).
    pub v: u32,
    /// True: a brand-new session (the shell was just started). False: a
    /// reattach — the bytes that follow are the rebuild image.
    pub created: bool,
    /// The session leader's pid (proof of identity across reattaches).
    pub pid: i32,
    /// Holder instance nonce: marks are only meaningful within one instance.
    pub inst: String,
    /// The `--since` mark was found in the holder's ring.
    pub since_found: bool,
    /// Bytes of output the holder produced after that mark.
    pub since_bytes: u64,
    /// Hook OSCs re-delivered after the image.
    pub hooks: u32,
    /// Detached output was dropped from the ring before the requested mark
    /// (the image says so in-band, too).
    pub gap: bool,
    /// The mirror was on the alternate screen (a full-screen TUI) at attach.
    pub alt: bool,
    pub cols: u16,
    pub rows: u16,
    /// Milliseconds spent building the image.
    pub build_ms: u64,
    /// systemd-logind verdict for this session's survival: "" (unknown / no
    /// logind), "ok", "linger", or "killed-on-logout".
    pub persist: String,
    /// This holder binary's sha256 (content address).
    pub build: String,
    /// The image rebuilds the session from its first byte (see
    /// `engine::ImageMeta::complete`). Absent from older holders: false —
    /// a client must then never replace its whole copy with the image.
    #[serde(default)]
    pub complete: bool,
}

/// `hmark` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MarkInfo {
    pub m: u64,
    /// Placed after ≥100ms of quiet: safe to checkpoint on through a
    /// re-rendering client (see `Engine::mark_idle`).
    pub idle: bool,
}

/// `hexit` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ExitInfo {
    pub code: i32,
}

/// `hkick` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct KickInfo {
    /// Free-form label of the client that took over (its ssh peer address
    /// when known) — shown to the user verbatim, never trusted.
    pub by: String,
}

/// `hnote` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NoteInfo {
    pub kind: String,
    pub text: String,
}

/// A parsed holder verb (the daemon side decodes the 7717 envelope itself
/// with its own scanner; this is the shared payload decoder).
#[derive(Debug, Clone, PartialEq)]
pub enum Verb {
    Attach(AttachInfo),
    Mark(MarkInfo),
    Exit(ExitInfo),
    Kick(KickInfo),
    Auth,
    Note(NoteInfo),
}

/// Decode a holder verb's JSON payload. Lenient (missing fields default),
/// strict on the verb name.
pub fn decode(verb: &str, json: &[u8]) -> Option<Verb> {
    Some(match verb {
        HATTACH => Verb::Attach(serde_json::from_slice(json).ok()?),
        HMARK => Verb::Mark(serde_json::from_slice(json).ok()?),
        HEXIT => Verb::Exit(serde_json::from_slice(json).ok()?),
        HKICK => Verb::Kick(serde_json::from_slice(json).unwrap_or_default()),
        HAUTH => Verb::Auth,
        HNOTE => Verb::Note(serde_json::from_slice(json).unwrap_or_default()),
        _ => return None,
    })
}

/// Parse a `SECRET_PREFIX` line (CR/LF already stripped): the secret and
/// the holder token Pulse assigned this connection. The token is NOT in the
/// remote command line (argv is world-readable); argv carries only a
/// one-shot nonce that `hauth` is stamped with. A keystroke that reached the
/// tty before the line (type-ahead after the client's flush) is ignored:
/// the LAST prefix on the line counts.
pub fn parse_secret_line(line: &[u8]) -> Option<([u8; 32], String)> {
    // Found bytewise: type-ahead in front of it need not be UTF-8.
    let at = memchr::memmem::rfind(line, SECRET_PREFIX.as_bytes())?;
    let s = std::str::from_utf8(&line[at..]).ok()?.trim();
    let rest = &s[SECRET_PREFIX.len()..];
    let (h, tok) = match rest.split_once(':') {
        Some((h, t)) => (h, t),
        None => (rest, ""),
    };
    if h.len() != 64 || tok.len() > 64 || !tok.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = crate::unhex(h)?;
    Some((v.try_into().ok()?, tok.to_string()))
}

/// The line Pulse types in answer to `hauth`: the secret and this
/// connection's holder token.
pub fn secret_line(secret: &[u8; 32], htok: &str) -> String {
    format!("{SECRET_PREFIX}{}:{htok}\r", crate::hex(secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbs_round_trip_and_stay_lenient() {
        let info = AttachInfo {
            v: 1,
            created: false,
            pid: 42,
            inst: "ab".into(),
            since_found: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&info).unwrap();
        assert_eq!(decode(HATTACH, json.as_bytes()), Some(Verb::Attach(info)));
        // An OLDER holder (fewer fields) and a NEWER one (extra fields) both
        // decode: fields are append-only.
        let old = decode(HATTACH, br#"{"v":1,"created":true,"pid":7}"#).unwrap();
        assert!(matches!(old, Verb::Attach(a) if a.created && a.pid == 7 && a.inst.is_empty()));
        let newer = decode(HATTACH, br#"{"v":9,"created":false,"future":[1,2]}"#).unwrap();
        assert!(matches!(newer, Verb::Attach(a) if a.v == 9 && !a.created));
        assert_eq!(decode(HMARK, br#"{"m":12}"#), Some(Verb::Mark(MarkInfo { m: 12, idle: false })));
        assert_eq!(decode(HMARK, br#"{"m":3,"idle":true}"#), Some(Verb::Mark(MarkInfo { m: 3, idle: true })));
        assert_eq!(decode("pre", b"{}"), None);
        let o = osc("tok", HMARK, r#"{"m":1}"#);
        assert!(o.starts_with(b"\x1b]7717;tok;hmark;"));
        assert!(o.ends_with(b"\x07"));
    }

    /// R11 (A3): the bytes both sides share.
    #[test]
    fn the_refusal_and_trailer_bytes_are_fixed() {
        assert_eq!(noauth_line("0a1b"), "PULSE-NOAUTH:0a1b");
        assert_eq!(SECRET_INERT_TRAILER, b"\x15x\x05\x15");
        assert!(!noauth_line("ab").contains(SECRET_PREFIX), "a refusal is never a secret line");
        assert_eq!((HAUTH_ACK, HAUTH_CLOSED), ("ack", "closed"));
    }

    #[test]
    fn secret_line_round_trip() {
        let mut s = [0u8; 32];
        for (i, b) in s.iter_mut().enumerate() {
            *b = i as u8 * 7;
        }
        let line = secret_line(&s, "0123456789abcdef");
        assert!(line.ends_with('\r'));
        assert_eq!(
            parse_secret_line(line.trim_end().as_bytes()),
            Some((s, "0123456789abcdef".to_string()))
        );
        // Type-ahead in front of the line does not lose the secret.
        let typed = format!("ls -la{}", line.trim_end());
        assert_eq!(parse_secret_line(typed.as_bytes()).map(|x| x.0), Some(s));
        // …even when it is not UTF-8 (a raw byte typed into the terminal).
        let mut raw = b"\xff\xfe x".to_vec();
        raw.extend_from_slice(line.trim_end().as_bytes());
        assert_eq!(parse_secret_line(&raw).map(|x| x.0), Some(s));
        assert_eq!(parse_secret_line(b"PULSE-SECRET:00"), None);
        assert_eq!(parse_secret_line(b"hello"), None);
        let bad_tok = format!("{SECRET_PREFIX}{}:zz;rm", crate::hex(&s));
        assert_eq!(parse_secret_line(bad_tok.as_bytes()), None);
    }
}
