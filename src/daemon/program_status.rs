//! r2-03: the OSC 7501 "program status" channel, the agent CLI's OWN report
//! of what it is doing.
//!
//! Claude Code (verified in the 2.1.337 bundle) probes for it at startup with
//! `ESC ] 7501 ; ? ST`, sent BEFORE its DA1 flush barrier. A terminal that
//! answers with any OSC 7501 whose data starts with `?` switches it on, and
//! from then on claude reports every root state change:
//!
//! ```text
//! ESC ] 7501 ; state=<s>:app=claude-code[:id=<child>][:kind=<k>][:progress=<n>][:title=<b64>][:msg=<b64>] BEL
//! ESC ] 7501 ; state=clear BEL                      (on exit / before the first report)
//! ```
//!
//! with `<s>` ∈ working | blocked | done | idle | error and, for `blocked`,
//! `<k>` ∈ permission | question | auth (or absent for a plain dialog).
//! Entries carrying `id=` describe sub-agents and background tasks; the
//! entry WITHOUT an id is the session itself.
//!
//! Why it matters here: it is the one status signal that survives every
//! layer of the user's real workflow (Pulse ssh → `sudo su` → root
//! `IS_SANDBOX=1 claude …`): it rides the pty, needs no hook, no consent
//! install in the root account's `~/.claude`, and no attribution. Every
//! heuristic it replaces (output-quiet timers, grid phrase scans) guesses
//! at exactly what this states.
//!
//! Two consumers share the one scanner:
//!   - the DAEMON answers the query (it is the terminal's single
//!     authoritative responder, like DA/CPR in `session::respond_to_queries`)
//!     — in stream order, so the reply precedes the DA1 answer claude uses
//!     as its barrier (a reply after the barrier reads as "unsupported");
//!   - the GUI parses the reports into `term_backend`'s agent status.
//!
//! Trust: a report is a SIGNAL (activity dot, NeedsYou, "a CLI is live"),
//! never authority — nothing here types, writes or routes input. The daemon
//! writes exactly one fixed reply, and only when the exact query arrives.

/// The OSC number.
const PREFIX: &[u8] = b"\x1b]7501;";

/// Longest body kept. A claude report is ≤ ~3KiB (title ≤192 chars and msg
/// ≤2048 chars, base64-inflated); anything longer is not one of them and is
/// skipped without buffering it.
const BODY_CAP: usize = 8 * 1024;

const BEL: u8 = 0x07;
const ESC: u8 = 0x1b;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// What one complete OSC 7501 sequence was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Osc7501 {
    /// `ESC]7501;?…` — the capability probe. `st` = it was ST-terminated
    /// (`ESC \`), so the reply mirrors that terminator (xterm convention).
    Query { st: bool },
    /// Any other body: a status report, raw (ASCII by construction of the
    /// sender; non-UTF-8 bytes are replaced).
    Report(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    /// Matching `PREFIX[..n]`.
    Prefix(usize),
    Body,
    /// Saw ESC inside the body: `\` ends it (ST), anything else aborts.
    BodyEsc,
    /// Over-long body: discard until its terminator.
    Skip,
    SkipEsc,
}

/// Streaming OSC 7501 scanner. Carries partial sequences across chunks;
/// bounded memory. Reads only — callers pass the bytes on unchanged.
pub(crate) struct Scanner {
    st: St,
    body: Vec<u8>,
}

impl Default for Scanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Scanner {
    pub(crate) fn new() -> Self {
        Self {
            st: St::Prefix(0),
            body: Vec::new(),
        }
    }

    /// Feed a chunk; returns every sequence COMPLETED inside it, each with
    /// the offset of the byte just past its terminator (chunk-relative).
    pub(crate) fn feed(&mut self, data: &[u8]) -> Vec<(usize, Osc7501)> {
        let mut out = Vec::new();
        // Fast path: plain text with no sequence in flight costs one memchr
        // per chunk (ESC is the only byte that can start one).
        if self.st == St::Prefix(0) && !data.contains(&ESC) {
            return out;
        }
        for (i, &b) in data.iter().enumerate() {
            match self.st {
                St::Prefix(n) => {
                    if b == PREFIX[n] {
                        if n + 1 == PREFIX.len() {
                            self.body.clear();
                            self.st = St::Body;
                        } else {
                            self.st = St::Prefix(n + 1);
                        }
                    } else {
                        // PREFIX has no self-overlap except its leading ESC.
                        self.st = St::Prefix(usize::from(b == ESC));
                    }
                }
                St::Body => match b {
                    BEL => {
                        out.push((i + 1, self.finish(false)));
                        self.st = St::Prefix(0);
                    }
                    ESC => self.st = St::BodyEsc,
                    CAN | SUB => self.abort(),
                    _ if self.body.len() >= BODY_CAP => {
                        self.body.clear();
                        self.st = St::Skip;
                    }
                    _ => self.body.push(b),
                },
                St::BodyEsc => {
                    if b == b'\\' {
                        out.push((i + 1, self.finish(true)));
                        self.st = St::Prefix(0);
                    } else {
                        // An ESC that is not ST starts a new sequence:
                        // abandon the body and re-read this byte as the one
                        // after an ESC.
                        self.abort();
                        self.st = after_esc(b);
                    }
                }
                St::Skip => match b {
                    BEL | CAN | SUB => self.abort(),
                    ESC => self.st = St::SkipEsc,
                    _ => {}
                },
                St::SkipEsc => {
                    self.abort();
                    self.st = after_esc(b);
                }
            }
        }
        out
    }

    fn abort(&mut self) {
        self.body.clear();
        self.st = St::Prefix(0);
    }

    fn finish(&mut self, st: bool) -> Osc7501 {
        let body = std::mem::take(&mut self.body);
        if body.first() == Some(&b'?') {
            Osc7501::Query { st }
        } else {
            Osc7501::Report(String::from_utf8_lossy(&body).into_owned())
        }
    }
}

/// The prefix state for byte `b` read right after an ESC that ended (or
/// aborted) a body: that ESC may itself begin the next sequence.
fn after_esc(b: u8) -> St {
    if b == PREFIX[1] {
        St::Prefix(2)
    } else {
        St::Prefix(usize::from(b == ESC))
    }
}

/// The daemon's answer to one `Query` — a fixed, content-free
/// acknowledgement (claude only checks that an OSC 7501 reply whose data
/// starts with `?` arrived), terminated the way the query was.
pub(crate) fn reply(st: bool) -> &'static [u8] {
    if st {
        b"\x1b]7501;?\x1b\\"
    } else {
        b"\x1b]7501;?\x07"
    }
}

/// Daemon side: scan a batch of PTY output and return the bytes to write
/// back for the queries it completed (empty — and nothing written — for any
/// stream that never asks).
pub(crate) fn replies_for(scanner: &mut Scanner, batch: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (_, ev) in scanner.feed(batch) {
        if let Osc7501::Query { st } = ev {
            out.extend_from_slice(reply(st));
        }
    }
    out
}

/// The session's state, as the agent itself reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    /// A turn is running (or queued).
    Working,
    /// Stopped on the user: a permission prompt, a question, a login, a
    /// dialog.
    Blocked,
    /// The last turn completed — the answer is waiting to be read.
    Done,
    /// Nothing asked yet, or the user stopped the turn.
    Idle,
    /// The last turn failed.
    Error,
}

/// What a `Blocked` state is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Permission,
    Question,
    Auth,
    /// A dialog, or a kind this build does not know.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    pub state: AgentState,
    pub kind: Option<BlockKind>,
    /// `app=` as reported (`claude-code`), charset-gated; None when absent
    /// or unprintable.
    pub app: Option<String>,
}

impl AgentStatus {
    /// The agent is waiting on the user: a decision (blocked), a finished
    /// answer (done) or a failure (error). `Idle` is not — nothing happened
    /// that the user has not already seen.
    pub fn needs_user(&self) -> bool {
        matches!(self.state, AgentState::Blocked | AgentState::Done | AgentState::Error)
    }
}

/// One parsed report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    /// The session's own (id-less) status.
    Root(AgentStatus),
    /// `state=clear` without an id: the session left (exit) or is about to
    /// re-announce itself.
    Clear,
    /// A sub-agent / background task entry (`id=`), or a clear of one —
    /// not the session's state.
    Child,
}

/// Parse a report body (`state=working:app=claude-code:…`). None for a body
/// without a recognisable `state` — unknown states are ignored rather than
/// guessed at.
pub fn parse_report(body: &str) -> Option<Report> {
    let mut state = None;
    let mut kind = None;
    let mut app = None;
    let mut child = false;
    for field in body.split(':') {
        let Some((k, v)) = field.split_once('=') else { continue };
        match k {
            "state" => state = Some(v),
            "kind" => kind = Some(v),
            "app" => app = Some(v),
            "id" => child = true,
            _ => {}
        }
    }
    let state = state?;
    if child {
        return Some(Report::Child);
    }
    let state = match state {
        "clear" => return Some(Report::Clear),
        "working" => AgentState::Working,
        "blocked" => AgentState::Blocked,
        "done" => AgentState::Done,
        "idle" => AgentState::Idle,
        "error" => AgentState::Error,
        _ => return None,
    };
    let kind = match kind {
        Some("permission") => BlockKind::Permission,
        Some("question") => BlockKind::Question,
        Some("auth") => BlockKind::Auth,
        _ => BlockKind::Other,
    };
    let kind = (state == AgentState::Blocked).then_some(kind);
    let app = app
        .filter(|a| {
            !a.is_empty()
                && a.len() <= 32
                && a.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .map(str::to_string);
    Some(Report::Root(AgentStatus { state, kind, app }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_split(sc: &mut Scanner, data: &[u8], at: &[usize]) -> Vec<Osc7501> {
        let mut out = Vec::new();
        let mut last = 0;
        for &c in at.iter().chain(std::iter::once(&data.len())) {
            out.extend(sc.feed(&data[last..c]).into_iter().map(|(_, e)| e));
            last = c;
        }
        out
    }

    /// The exact probe claude 2.1.337 writes (BEL and ST forms) is a Query,
    /// and the reply mirrors its terminator.
    #[test]
    fn query_is_recognised_and_answered_in_kind() {
        let mut sc = Scanner::new();
        assert_eq!(
            sc.feed(b"\x1b]7501;?\x07"),
            vec![(9, Osc7501::Query { st: false })]
        );
        assert_eq!(
            sc.feed(b"ab\x1b]7501;?\x1b\\cd"),
            vec![(12, Osc7501::Query { st: true })]
        );
        assert_eq!(reply(false), b"\x1b]7501;?\x07");
        assert_eq!(reply(true), b"\x1b]7501;?\x1b\\");
    }

    /// Split anywhere — inside the prefix, the body, between ESC and `\` —
    /// the query still completes exactly once.
    #[test]
    fn query_split_across_chunks() {
        let probe = b"\x1b[>0q\x1b[?u\x1b]7501;?\x1b\\\x1b[c";
        for cut in 1..probe.len() {
            let mut sc = Scanner::new();
            let evs = feed_split(&mut sc, probe, &[cut]);
            assert_eq!(evs, vec![Osc7501::Query { st: true }], "cut at {cut}");
        }
        // Byte-at-a-time.
        let mut sc = Scanner::new();
        let cuts: Vec<usize> = (1..probe.len()).collect();
        assert_eq!(feed_split(&mut sc, probe, &cuts), vec![Osc7501::Query { st: true }]);
    }

    /// Condition 1 (lead): a stream that never asks gets NOTHING written back
    /// — plain output, other OSCs, look-alike numbers, and unsolicited status
    /// reports all produce an empty reply.
    #[test]
    fn no_query_no_reply() {
        let streams: &[&[u8]] = &[
            b"hello world\r\n",
            b"\x1b]0;title\x07\x1b]7;file:///x\x07\x1b]133;A\x07",
            b"\x1b]75011;?\x07\x1b]750;?\x07\x1b]7502;?\x07",
            b"\x1b]7501;state=working:app=claude-code\x07",
            b"\x1b]7501;state=clear\x1b\\",
            b"\x1b[c\x1b[6n\x1b[>0q",
            b"7501;?\x07",
        ];
        for s in streams {
            let mut sc = Scanner::new();
            assert!(replies_for(&mut sc, s).is_empty(), "{:?}", String::from_utf8_lossy(s));
        }
    }

    /// Reports come out raw, with their end offsets.
    #[test]
    fn reports_are_returned_with_offsets() {
        let mut sc = Scanner::new();
        let s = b"x\x1b]7501;state=clear\x07\x1b]7501;state=working:app=claude-code\x07y";
        let evs = sc.feed(s);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0], (20, Osc7501::Report("state=clear".into())));
        assert_eq!(evs[1].1, Osc7501::Report("state=working:app=claude-code".into()));
        assert_eq!(&s[evs[1].0..], b"y");
    }

    /// Aborts: CAN/SUB cancel, a foreign ESC sequence ends the body (and is
    /// itself re-scanned), an over-long body is dropped without buffering
    /// and the scanner recovers for the next real sequence.
    #[test]
    fn malformed_bodies_never_complete() {
        let mut sc = Scanner::new();
        assert!(sc.feed(b"\x1b]7501;?\x18").is_empty());
        assert!(sc.feed(b"\x1b]7501;state=working\x1a").is_empty());
        // ESC ] restarts: the second sequence is the one that completes.
        assert_eq!(
            sc.feed(b"\x1b]7501;state=work\x1b]7501;?\x07"),
            vec![(26, Osc7501::Query { st: false })]
        );
        let mut big = b"\x1b]7501;state=".to_vec();
        big.extend(std::iter::repeat_n(b'a', BODY_CAP + 10));
        big.push(BEL);
        assert!(sc.feed(&big).is_empty());
        assert!(sc.body.capacity() <= BODY_CAP + 64, "skip must not buffer");
        assert_eq!(sc.feed(b"\x1b]7501;?\x07").len(), 1, "recovers");
    }

    /// What the ingest loop writes back to the pty for one batch: the 7501
    /// replies (`replies_for`), then the parser's own replies, through the
    /// REAL `session::respond_to_queries_with`.
    fn ingest_reply(batch: &[u8]) -> Vec<u8> {
        use alacritty_terminal::sync::FairMutex;
        use alacritty_terminal::term::{test::TermSize, Config, Term};
        use parking_lot::Mutex;
        use std::io::Write;
        use std::sync::{mpsc, Arc};

        #[derive(Clone)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (tx, rx) = mpsc::channel();
        let term = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &TermSize::new(80, 24),
            super::super::session::EventProxy::new(tx),
        )));
        let buf = Arc::new(Mutex::new(Vec::new()));
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(Sink(buf.clone()))));
        let mut scanner = Scanner::new();
        let pre = replies_for(&mut scanner, batch);
        super::super::ImmediateProcessor::new().advance(&mut *term.lock(), batch);
        super::super::session::respond_to_queries_with(
            uuid::Uuid::new_v4(),
            &pre,
            &rx,
            &term,
            &writer,
        );
        let out = buf.lock().clone();
        out
    }

    /// Condition 1 + ordering (lead): claude's real probe burst — XTVERSION,
    /// kitty-keys, the 7501 probe, then the DA1 barrier — gets the 7501
    /// reply BEFORE the DA1 answer (after it, claude records "no reply").
    /// The same burst without the 7501 probe gets byte-identical replies to
    /// the pre-r2-03 path (`respond_to_queries`, no prefix).
    #[test]
    fn reply_precedes_the_da1_barrier_and_absent_query_changes_nothing() {
        let probe = b"\x1b[>0q\x1b[?u\x1b]7501;?\x1b\\\x1b[c";
        let out = ingest_reply(probe);
        let s = String::from_utf8_lossy(&out).into_owned();
        let r = s.find("\x1b]7501;?\x1b\\").expect("7501 answered");
        let da = s.find("\x1b[?").expect("DA1 answered");
        assert!(r < da, "7501 reply must lead the DA1 answer: {s:?}");
        assert_eq!(s.matches("7501").count(), 1, "exactly one reply");

        let without = b"\x1b[>0q\x1b[?u\x1b[c";
        let out = ingest_reply(without);
        assert!(!out.windows(4).any(|w| w == b"7501"), "never unsolicited");
        assert!(out.starts_with(b"\x1b[?"), "the DA1 answer alone: {out:?}");
        // An unsolicited status report (a claude whose capability was settled
        // elsewhere, or a program faking it) is never answered either.
        let out = ingest_reply(b"\x1b]7501;state=working:app=claude-code\x07");
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn parse_root_states() {
        let p = parse_report;
        assert_eq!(
            p("state=working:app=claude-code:progress=40:msg=YQ=="),
            Some(Report::Root(AgentStatus {
                state: AgentState::Working,
                kind: None,
                app: Some("claude-code".into())
            }))
        );
        assert_eq!(
            p("state=blocked:app=claude-code:kind=permission:msg=dHJ1c3Q="),
            Some(Report::Root(AgentStatus {
                state: AgentState::Blocked,
                kind: Some(BlockKind::Permission),
                app: Some("claude-code".into())
            }))
        );
        for (s, k) in [
            ("question", BlockKind::Question),
            ("auth", BlockKind::Auth),
            ("weird", BlockKind::Other),
        ] {
            let Some(Report::Root(st)) = p(&format!("state=blocked:kind={s}")) else {
                panic!("{s}")
            };
            assert_eq!(st.kind, Some(k));
        }
        let Some(Report::Root(st)) = p("state=blocked:app=claude-code") else { panic!() };
        assert_eq!(st.kind, Some(BlockKind::Other));
        assert!(st.needs_user());
        for (s, want, needs) in [
            ("done", AgentState::Done, true),
            ("idle", AgentState::Idle, false),
            ("error", AgentState::Error, true),
            ("working", AgentState::Working, false),
        ] {
            let Some(Report::Root(st)) = p(&format!("state={s}:app=claude-code")) else {
                panic!("{s}")
            };
            assert_eq!(st.state, want);
            assert_eq!(st.kind, None, "kind only rides blocked");
            assert_eq!(st.needs_user(), needs, "{s}");
        }
        assert_eq!(p("state=clear"), Some(Report::Clear));
        assert_eq!(p("state=clear:id=abc"), Some(Report::Child));
        assert_eq!(p("id=t1:state=working:title=eA=="), Some(Report::Child));
        assert_eq!(p("state=dancing:app=x"), None, "unknown state ignored");
        assert_eq!(p("app=claude-code"), None);
        assert_eq!(p(""), None);
        // Hostile app names are dropped, the state still stands.
        let Some(Report::Root(st)) = p("state=idle:app=\u{1b}[31mx") else { panic!() };
        assert_eq!(st.app, None);
    }
}
