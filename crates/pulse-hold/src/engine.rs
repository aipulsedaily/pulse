//! The holder's terminal engine: a screen-only mirror of the PTY, a bounded
//! byte ring with keyframes, the marks Pulse quotes back, and the reattach
//! image builder. Pure (no IO), so it is unit-tested on every platform.
//!
//! # The splice contract
//!
//! While a client is attached the holder stamps `hmark` OSCs into the stream
//! at VT ground state, and every byte the client receives is also in the
//! ring at the same offset. The local daemon journals what it receives and
//! remembers the last mark it made durable. On reattach it sends that mark;
//! the image is then
//!
//!   1. a scratch terminal replayed from the nearest keyframe at or before
//!      the mark, with its scrollback CLEARED at the mark — so its history
//!      holds exactly the lines that scrolled off after the mark, and its
//!      screen holds everything still visible;
//!   2. serialized with Pulse's own `serialize_term` (primary grid), plus the
//!      live mirror's alternate-screen frame when a TUI is up;
//!   3. followed by the integration hook OSCs (7717, 133, 9;9, 7) seen after
//!      the mark, re-delivered in order.
//!
//! The local side keeps its journal up to the mark, erases the screen there
//! (a fresh ConPTY swallows an in-band clear, so the erase must be local),
//! and appends the image: no line is lost and none is duplicated.
//!
//! # Memory
//!
//! The mirror keeps NO scrollback (it answers queries, knows the live screen
//! and feeds keyframes); history lives in the ring and is only materialized,
//! transiently, in the scratch terminal of an attach. Ring cap, keyframe
//! spacing and the image's scrollback are `Config`.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use alacritty_terminal::event::{Event, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{self, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, Rgb};

use crate::daemon::serialize;
use crate::daemon::session::EventProxy;
use crate::daemon::ImmediateProcessor;
use crate::ground::Ground;
use crate::verbs;
use crate::wire::Since;

/// Geometry limits for anything that arrives from a client or the command
/// line: a 65535x65535 request must never reach the mirror's allocator.
pub const MAX_COLS: u16 = 1000;
pub const MAX_ROWS: u16 = 500;

/// Clamp a requested terminal size into what the holder will allocate.
pub fn clamp_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(2, MAX_COLS), rows.clamp(2, MAX_ROWS))
}

/// The largest reattach image (screen + scrollback) the holder sends; a
/// larger one is rebuilt with less scrollback and reported as a gap.
pub const IMAGE_CAP: usize = 8 << 20;
/// The most re-delivered hook bytes an image carries (newest kept).
pub const HOOKS_CAP: usize = 512 << 10;
/// The most ring bytes an image replays (beyond them, the 10,000-line
/// scrollback is full anyway): bounds the time one attach blocks the loop.
pub const REPLAY_CAP: u64 = 12 << 20;

/// Engine tunables. `Default` is the shipped configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Ring capacity in bytes: detached output beyond this is dropped
    /// (oldest first, at keyframe granularity) and the image says so.
    pub ring_cap: usize,
    /// Output bytes between keyframes.
    pub kf_every: usize,
    /// Output bytes between size-triggered marks.
    pub mark_every: usize,
    /// Scrollback lines an image can carry ("the last 10,000 lines of
    /// detached output").
    pub scrollback: usize,
    /// Largest image sent in one attach (`IMAGE_CAP`).
    pub image_cap: usize,
    /// Most ring bytes one image replays (`REPLAY_CAP`).
    pub replay_cap: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ring_cap: 48 << 20,
            kf_every: 1 << 20,
            mark_every: 16 << 10,
            scrollback: 10_000,
            image_cap: IMAGE_CAP,
            replay_cap: REPLAY_CAP,
        }
    }
}

/// A replay starting point: the mirror's state at `off`, as bytes a blank
/// terminal of `cols`×`rows` turns into that state.
#[derive(Debug, Clone)]
struct Keyframe {
    off: u64,
    cols: u16,
    rows: u16,
    /// The primary screen under an alt-screen TUI, at the size it was
    /// captured (it must be replayed at THAT size, then resized).
    under: Option<(u16, u16, Vec<u8>)>,
    bytes: Vec<u8>,
}

impl Keyframe {
    fn cost(&self) -> usize {
        self.bytes.len() + self.under.as_ref().map_or(0, |u| u.2.len())
    }
}

/// What an attach produced, besides the bytes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImageMeta {
    pub since_found: bool,
    pub since_bytes: u64,
    pub hooks: u32,
    pub gap: bool,
    pub alt: bool,
    pub build_ms: u64,
    /// The image rebuilds the session FROM ITS FIRST BYTE: the replay
    /// started at the stream's origin (nothing evicted from the ring, no
    /// replay window applied), no history scrolled out of what the image
    /// keeps, nothing trimmed for size, every re-delivered hook kept. Only
    /// such an image may replace a client's whole copy of the session — the
    /// one statement `gap` (relative to a mark) cannot make without a mark.
    pub complete: bool,
}

pub struct Engine {
    cfg: Config,
    mirror: Term<EventProxy>,
    parser: ImmediateProcessor,
    events: Receiver<Event>,
    ground: Ground,
    ring: VecDeque<u8>,
    /// Absolute stream offset of `ring[0]` (bytes ever dropped).
    ring_start: u64,
    /// (mark id, absolute offset just past the mark), ascending.
    marks: VecDeque<(u64, u64)>,
    next_mark: u64,
    /// Geometry changes: (absolute offset, cols, rows), ascending.
    resizes: VecDeque<(u64, u16, u16)>,
    keyframes: VecDeque<Keyframe>,
    since_kf: usize,
    since_mark: usize,
    /// The primary screen captured right before the last alt-screen enter
    /// (the primary grid is unreachable while a TUI is up), with its size.
    underlay: (u16, u16, Vec<u8>),
    cols: u16,
    rows: u16,
    inst: String,
    /// The attached client reads this stream directly (the pipe lane): no
    /// re-rendering ConPTY between us, so a mark needs only VT ground.
    direct: bool,
    /// R16 (A5, Astra 10): the queries the mirror does not answer itself
    /// (DA3, DECRQSS), found in the output stream.
    queries: crate::replies::QueryScan,
    /// The answers owed so far, in the order the queries came (the mirror's
    /// own, drained from its events, and `queries`' interleaved at their
    /// offsets) — `take_reply_list` hands them on.
    answers: Vec<Vec<u8>>,
    /// Scratch replays performed (tests: an image parses the ring once).
    #[cfg(test)]
    replays: std::cell::Cell<u32>,
}

fn new_term(cols: u16, rows: u16, history: usize) -> (Term<EventProxy>, Receiver<Event>) {
    let (tx, rx) = mpsc::channel();
    let t = Term::new(
        term::Config {
            scrolling_history: history,
            ..term::Config::default()
        },
        &TermSize::new(cols.max(2) as usize, rows.max(2) as usize),
        EventProxy::new(tx),
    );
    (t, rx)
}

/// Parse `bytes[from..to]` into `t`, leaving out the `skips` ranges (OSC
/// body bytes past `OSC_PARSE_CAP`: the parser stays inside that string
/// either way, it just does not buffer them).
fn advance_skipping(
    p: &mut ImmediateProcessor,
    t: &mut Term<EventProxy>,
    bytes: &[u8],
    from: usize,
    to: usize,
    skips: &[(usize, usize)],
) {
    let mut pos = from;
    for &(a, b) in skips {
        if b <= pos || a >= to {
            continue;
        }
        if a > pos {
            p.advance(t, &bytes[pos..a]);
        }
        pos = b.min(to);
    }
    if pos < to {
        p.advance(t, &bytes[pos..to]);
    }
}

/// A scratch terminal's parser fed the way the mirror is (`advance_skipping`
/// against its own ground tracker).
struct Scratch {
    p: ImmediateProcessor,
    g: Ground,
}

impl Scratch {
    fn feed(&mut self, d: &mut Term<EventProxy>, s: &[u8]) {
        self.g.feed(s);
        advance_skipping(&mut self.p, d, s, 0, s.len(), self.g.skips());
    }
}

/// Non-default modes, re-asserted after a keyframe's frame (the same set
/// `serialize_term` re-asserts).
fn mode_trailer(term: &Term<EventProxy>) -> Vec<u8> {
    let mode = *term.mode();
    let mut out = Vec::new();
    let pairs: [(TermMode, &str); 10] = [
        (TermMode::APP_CURSOR, "\x1b[?1h"),
        (TermMode::APP_KEYPAD, "\x1b="),
        (TermMode::BRACKETED_PASTE, "\x1b[?2004h"),
        (TermMode::MOUSE_REPORT_CLICK, "\x1b[?1000h"),
        (TermMode::MOUSE_DRAG, "\x1b[?1002h"),
        (TermMode::MOUSE_MOTION, "\x1b[?1003h"),
        (TermMode::SGR_MOUSE, "\x1b[?1006h"),
        (TermMode::UTF8_MOUSE, "\x1b[?1005h"),
        (TermMode::ALTERNATE_SCROLL, "\x1b[?1007h"),
        (TermMode::FOCUS_IN_OUT, "\x1b[?1004h"),
    ];
    for (m, s) in pairs {
        if mode.contains(m) {
            out.extend_from_slice(s.as_bytes());
        }
    }
    if mode.contains(TermMode::INSERT) {
        out.extend_from_slice(b"\x1b[4h");
    }
    out
}

fn color_sgr(c: Color, bg: bool, out: &mut String) {
    match c {
        Color::Named(n) => {
            let idx = n as usize;
            if idx < 8 {
                out.push_str(&format!(";{}", if bg { 40 } else { 30 } + idx));
            } else if idx < 16 {
                out.push_str(&format!(";{}", if bg { 100 } else { 90 } + idx - 8));
            }
            // Foreground/Background/the dim variants: the reset already
            // selected the default.
        }
        Color::Indexed(i) => out.push_str(&format!(";{};5;{i}", if bg { 48 } else { 38 })),
        Color::Spec(Rgb { r, g, b }) => {
            out.push_str(&format!(";{};2;{r};{g};{b}", if bg { 48 } else { 38 }))
        }
    }
}

/// The cursor's current pen (the attributes new text is drawn with).
fn pen_sgr(term: &Term<EventProxy>) -> Vec<u8> {
    let t = &term.grid().cursor.template;
    let mut s = String::from("\x1b[0");
    let f = t.flags;
    for (flag, code) in [
        (Flags::BOLD, ";1"),
        (Flags::DIM, ";2"),
        (Flags::ITALIC, ";3"),
        (Flags::UNDERLINE, ";4"),
        (Flags::INVERSE, ";7"),
        (Flags::HIDDEN, ";8"),
        (Flags::STRIKEOUT, ";9"),
    ] {
        if f.contains(flag) {
            s.push_str(code);
        }
    }
    color_sgr(t.fg, false, &mut s);
    color_sgr(t.bg, true, &mut s);
    s.push('m');
    s.into_bytes()
}

/// The visible grid as exact bytes for a blank terminal of the same size:
/// absolute rows, cursor, wrap/visibility (`capture_alt_frame`), then the
/// input modes and the pen. With no scrollback on the mirror this is the
/// whole screen state that matters for replaying what follows.
fn screen_state(term: &Term<EventProxy>, margins: Option<(u16, u16)>) -> Vec<u8> {
    let mut v = serialize::capture_alt_frame(term);
    v.extend(mode_trailer(term));
    // DECSTBM and DECOM both home the cursor, and under DECOM the cursor is
    // addressed relative to the top margin: re-assert them AFTER the frame
    // and put the cursor back where the mirror has it.
    let origin = term.mode().contains(TermMode::ORIGIN);
    if margins.is_some() || origin {
        let rows = term.screen_lines() as u16;
        let (top, bottom) = margins.unwrap_or((1, rows));
        if margins.is_some() && top < bottom {
            v.extend_from_slice(format!("\x1b[{top};{bottom}r").as_bytes());
        }
        let cur = term.grid().cursor.point;
        let row = cur.line.0.max(0) as u16 + 1;
        let row = if origin { row.saturating_sub(top - 1).max(1) } else { row };
        if origin {
            v.extend_from_slice(b"\x1b[?6h");
        }
        v.extend_from_slice(format!("\x1b[{row};{}H", cur.column.0 + 1).as_bytes());
    }
    v.extend(pen_sgr(term));
    v
}

/// Streaming OSC collector for hook re-delivery: OSC bodies terminated by BEL
/// or ST, across slice boundaries.
#[derive(Default)]
struct OscCollect {
    st: u8, // 0 ground, 1 esc, 2 in-osc, 3 in-osc after esc
    body: Vec<u8>,
    overflow: bool,
}

impl OscCollect {
    fn feed(&mut self, bytes: &[u8], mut done: impl FnMut(&[u8])) {
        for &b in bytes {
            match self.st {
                0 => {
                    if b == 0x1b {
                        self.st = 1;
                    }
                }
                1 => {
                    if b == b']' {
                        self.st = 2;
                        self.body.clear();
                        self.overflow = false;
                    } else if b != 0x1b {
                        self.st = 0;
                    }
                }
                2 => match b {
                    0x07 => {
                        if !self.overflow {
                            done(&self.body);
                        }
                        self.st = 0;
                    }
                    0x1b => self.st = 3,
                    0x18 | 0x1a => self.st = 0,
                    _ => {
                        if self.body.len() < 64 * 1024 {
                            self.body.push(b);
                        } else {
                            self.overflow = true;
                        }
                    }
                },
                _ => {
                    if b == b'\\' && !self.overflow {
                        done(&self.body);
                    }
                    self.st = if b == b']' { 2 } else if b == 0x1b { 1 } else { 0 };
                    if self.st == 2 {
                        self.body.clear();
                        self.overflow = false;
                    }
                }
            }
        }
    }
}

/// Is this OSC body one of Pulse's integration hooks worth re-delivering?
/// The holder's own verbs are never re-delivered (they described a
/// connection that is gone).
fn is_redeliverable(body: &[u8]) -> bool {
    if let Some(rest) = body.strip_prefix(b"7717;") {
        // `<token>;<verb>;…` — skip holder verbs.
        let mut parts = rest.splitn(3, |&c| c == b';');
        let _tok = parts.next();
        let verb = parts.next().unwrap_or(b"");
        return !std::str::from_utf8(verb).is_ok_and(verbs::is_holder_verb);
    }
    body.starts_with(b"133;") || body.starts_with(b"9;9;") || body.starts_with(b"7;")
}

impl Engine {
    pub fn new(cols: u16, rows: u16, inst: String, cfg: Config) -> Self {
        let (cols, rows) = clamp_size(cols, rows);
        let (mirror, events) = new_term(cols, rows, 0);
        let mut e = Self {
            cfg,
            mirror,
            parser: ImmediateProcessor::new(),
            events,
            ground: Ground::new(),
            ring: VecDeque::new(),
            ring_start: 0,
            marks: VecDeque::new(),
            next_mark: 1,
            resizes: VecDeque::new(),
            keyframes: VecDeque::new(),
            since_kf: 0,
            since_mark: 0,
            underlay: (0, 0, Vec::new()),
            cols,
            rows,
            inst,
            direct: false,
            queries: crate::replies::QueryScan::default(),
            answers: Vec::new(),
            #[cfg(test)]
            replays: std::cell::Cell::new(0),
        };
        e.ground.set_rows(rows);
        e.keyframes.push_back(Keyframe {
            off: 0,
            cols: e.cols,
            rows: e.rows,
            under: None,
            bytes: Vec::new(),
        });
        e
    }

    pub fn inst(&self) -> &str {
        &self.inst
    }

    /// Absolute offset of the next byte.
    pub fn head(&self) -> u64 {
        self.ring_start + self.ring.len() as u64
    }

    pub fn ring_len(&self) -> usize {
        self.ring.len()
    }

    pub fn ring_start(&self) -> u64 {
        self.ring_start
    }

    pub fn keyframes(&self) -> usize {
        self.keyframes.len()
    }

    pub fn marks(&self) -> usize {
        self.marks.len()
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    pub fn is_alt(&self) -> bool {
        serialize::is_alt_screen(&self.mirror)
    }

    pub fn at_ground(&self) -> bool {
        self.ground.at_ground()
    }

    /// Output bytes since the last mark.
    pub fn since_mark(&self) -> usize {
        self.since_mark
    }

    /// A size-triggered mark is due (the caller only marks while attached).
    pub fn mark_due(&self) -> bool {
        self.since_mark >= self.cfg.mark_every && self.mark_safe()
    }

    /// A mark may be placed now: VT ground, AND the screen the client shows
    /// must equal ours at this point. Through Windows ConPTY that is not a
    /// given right after a line feed scrolled the screen: conhost defers
    /// emitting the scroll until something is painted on the new bottom row
    /// (field-proven — the spliced journal lost exactly the one line that
    /// scroll would have pushed into history). So a mark never lands while
    /// the primary screen's cursor sits on a blank bottom row: the client
    /// may still be one (or more) scrolls behind there.
    pub fn mark_safe(&self) -> bool {
        if !self.ground.at_ground() {
            return false;
        }
        if self.is_alt() || self.direct {
            return true;
        }
        let g = self.mirror.grid();
        let cur = g.cursor.point;
        let bottom = g.screen_lines() as i32 - 1;
        if cur.line.0 != bottom {
            return true;
        }
        let row = &g[Line(bottom)];
        (0..g.columns()).any(|c| row[Column(c)].c != ' ')
    }

    /// PTY output: mirror + ring + keyframe/eviction bookkeeping.
    pub fn ingest(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // TEST ONLY (harness S15, never in a shipped build): a panic inside
        // the engine, to prove the holder contains it.
        #[cfg(feature = "test-faults")]
        if memchr::memmem::find(bytes, b"\x1b]7719;panic\x07").is_some() {
            panic!("test fault: engine panic");
        }
        // The mirror reads exactly the bytes the ring keeps and the client
        // receives — nothing is ever injected into one and not the others.
        let alts = self.ground.feed(bytes);
        let skips = self.ground.skips().to_vec();
        // R16 (A5, Astra 10): the parse is also cut right after every query
        // the mirror does not answer (DA3, DECRQSS): the mirror's own
        // answers to what came before it are taken first, then its answer —
        // one list, in the order the program asked.
        let owed = self.queries.feed(bytes);
        let mut cuts: Vec<(usize, Option<&'static [u8]>)> = alts.into_iter().map(|i| (i, None)).chain(owed.into_iter().map(|(i, a)| (i, Some(a)))).collect();
        cuts.sort_by_key(|c| c.0);
        let mut pos = 0;
        for (idx, answer) in cuts {
            advance_skipping(&mut self.parser, &mut self.mirror, bytes, pos, idx, &skips);
            pos = idx;
            match answer {
                Some(a) => {
                    self.drain_events();
                    self.answers.push(a.to_vec());
                }
                None => {
                    if !self.is_alt() {
                        // Everything before the switch's final byte still
                        // renders on the primary grid; snapshot it right
                        // before it goes.
                        self.underlay = (self.cols, self.rows, screen_state(&self.mirror, self.ground.margins()));
                    }
                }
            }
        }
        advance_skipping(&mut self.parser, &mut self.mirror, bytes, pos, bytes.len(), &skips);
        self.ring.extend(bytes);
        self.since_kf += bytes.len();
        self.since_mark += bytes.len();
        if self.since_kf >= self.cfg.kf_every && self.ground.at_ground() {
            self.take_keyframe();
        }
        self.evict();
    }

    /// Ingest PTY output and, when `want` (the caller's size/time policy),
    /// place a mark where it is safe: after the whole chunk, or — the common
    /// streaming shape, which ends every write with a line feed onto a blank
    /// bottom row — just before the trailing CR/LF run. Returns the
    /// client-bound bytes (the output with the mark spliced in) and whether
    /// a mark was placed.
    pub fn ingest_with_mark(&mut self, bytes: &[u8], want: bool, htok: &str) -> (Vec<u8>, bool) {
        let tail = bytes.iter().rev().take_while(|&&b| b == b'\n' || b == b'\r').count();
        if want && tail > 0 && tail < bytes.len() {
            let (head, nl) = bytes.split_at(bytes.len() - tail);
            self.ingest(head);
            let mut out = head.to_vec();
            let marked = self.mark_safe();
            if marked {
                out.extend(self.mark(htok));
            }
            self.ingest(nl);
            out.extend_from_slice(nl);
            return (out, marked);
        }
        self.ingest(bytes);
        let mut out = bytes.to_vec();
        let marked = want && self.mark_safe();
        if marked {
            out.extend(self.mark(htok));
        }
        (out, marked)
    }

    /// Stamp a mark into the stream (ring included) and return its bytes for
    /// the attached client. Callers ensure `mark_safe()`.
    pub fn mark(&mut self, htok: &str) -> Vec<u8> {
        self.mark_with(htok, false)
    }

    /// A mark placed after the stream has been QUIET (`idle`): nothing
    /// follows it closely enough for a re-rendering client (Windows ConPTY
    /// paints whole input chunks before passing an OSC through) to move
    /// output across it — the only marks a client should checkpoint on.
    pub fn mark_idle(&mut self, htok: &str) -> Vec<u8> {
        self.mark_with(htok, true)
    }

    fn mark_with(&mut self, htok: &str, idle: bool) -> Vec<u8> {
        let id = self.next_mark;
        self.next_mark += 1;
        let json = if idle { format!("{{\"m\":{id},\"idle\":true}}") } else { format!("{{\"m\":{id}}}") };
        let osc = verbs::osc(htok, verbs::HMARK, &json);
        // A mark is an OSC: the mirror ignores it, the ground stays ground.
        self.ground.feed(&osc);
        self.ring.extend(&osc);
        self.marks.push_back((id, self.head()));
        self.since_mark = 0;
        osc
    }

    /// Bytes that are part of the client stream but not PTY output (the
    /// attach verbs): kept in the ring so ring offsets keep matching what
    /// the client journaled.
    pub fn append_meta(&mut self, bytes: &[u8]) {
        self.ground.feed(bytes);
        self.ring.extend(bytes);
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = clamp_size(cols, rows);
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        self.ground.reset_margins();
        self.ground.set_rows(rows);
        self.cols = cols;
        self.rows = rows;
        self.mirror
            .resize(TermSize::new(cols as usize, rows as usize));
        self.resizes.push_back((self.head(), cols, rows));
    }

    /// Answers to the VT queries the application issued (DSR, DA, OSC color,
    /// text-area size), in order. ALWAYS drains: the caller writes them to
    /// the PTY only while no client is attached (exactly one responder —
    /// the attached terminal answers otherwise).
    pub fn take_replies(&mut self) -> Vec<u8> {
        self.take_reply_list().concat()
    }

    /// The same answers, one entry per query, in order (the holder tracks
    /// each query until the attached terminal's matching reply retires it).
    pub fn take_reply_list(&mut self) -> Vec<Vec<u8>> {
        self.drain_events();
        let mut replies = std::mem::take(&mut self.answers);
        replies.retain(|r| !r.is_empty());
        replies
    }

    /// The mirror's answers to the queries parsed so far, appended to
    /// `answers` in order.
    fn drain_events(&mut self) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                Event::PtyWrite(s) => self.answers.push(s.into_bytes()),
                Event::ColorRequest(index, fmt) => {
                    let (r, g, b) = crate::palette::query_rgb(index);
                    self.answers.push(fmt(Rgb { r, g, b }).into_bytes());
                }
                Event::TextAreaSizeRequest(fmt) => {
                    self.answers.push(
                        fmt(WindowSize {
                            num_cols: self.cols,
                            num_lines: self.rows,
                            cell_width: 8,
                            cell_height: 16,
                        })
                        .into_bytes(),
                    );
                }
                _ => {}
            }
        }
    }

    /// Bytes that put a client's parser into the state the stream is in
    /// now (see `Ground::reopen`): an attach completed while a long string
    /// is still arriving ends its image with them.
    pub fn reopen(&self) -> Vec<u8> {
        self.ground.reopen()
    }

    /// The attached client reads the stream directly (pipe lane): marks
    /// need only VT ground there (no ConPTY re-rendering to wait out).
    pub fn set_direct_client(&mut self, direct: bool) {
        self.direct = direct;
    }

    fn snapshot(&self) -> Keyframe {
        let margins = self.ground.margins();
        let (under, mut bytes) = if self.is_alt() {
            let mut v = b"\x1b[?1049h".to_vec();
            v.extend(screen_state(&self.mirror, margins));
            (Some(self.underlay.clone()), v)
        } else {
            (None, screen_state(&self.mirror, margins))
        };
        // Taken off ground (only the hard ceiling does that, inside a string
        // that never ends): a replay from here must read the rest of that
        // string as the mirror does, not as text.
        bytes.extend(self.ground.reopen());
        Keyframe {
            off: self.head(),
            cols: self.cols,
            rows: self.rows,
            under,
            bytes,
        }
    }

    fn take_keyframe(&mut self) {
        let k = self.snapshot();
        self.keyframes.push_back(k);
        self.since_kf = 0;
    }

    /// Ring plus keyframe payloads: what the memory ceiling counts.
    fn footprint(&self) -> usize {
        self.ring.len() + self.keyframes.iter().map(Keyframe::cost).sum::<usize>()
    }

    fn evict(&mut self) {
        while self.footprint() > self.cfg.ring_cap && self.keyframes.len() >= 2 {
            let next = self.keyframes[1].off;
            let drop_n = (next - self.ring_start) as usize;
            self.ring.drain(..drop_n);
            self.ring_start = next;
            self.keyframes.pop_front();
        }
        // HARD ceiling, whatever the stream does: with no second keyframe
        // to cut at (a stream that has not been at ground for a whole
        // keyframe interval), start over from a snapshot of the mirror at
        // the head. The detached output before it is gone — every image
        // asked for an older mark then reports the gap honestly.
        if self.footprint() > self.cfg.ring_cap + self.cfg.ring_cap / 8 {
            let k = self.snapshot();
            self.ring_start = self.head();
            self.ring.clear();
            self.ring.shrink_to(self.cfg.kf_every.min(self.cfg.ring_cap));
            self.keyframes.clear();
            self.keyframes.push_back(k);
            self.since_kf = 0;
        }
        while self.marks.front().is_some_and(|&(_, off)| off < self.ring_start) {
            self.marks.pop_front();
        }
        while self.resizes.front().is_some_and(|&(off, _, _)| off <= self.ring_start) {
            self.resizes.pop_front();
        }
    }

    /// Call `f` with the ring bytes in absolute range [from, to), in order.
    fn ring_range(&self, from: u64, to: u64, mut f: impl FnMut(&[u8])) {
        let from = from.max(self.ring_start);
        let to = to.min(self.head());
        if to <= from {
            return;
        }
        let a = (from - self.ring_start) as usize;
        let b = (to - self.ring_start) as usize;
        let (s1, s2) = self.ring.as_slices();
        if a < s1.len() {
            f(&s1[a..b.min(s1.len())]);
        }
        if b > s1.len() {
            f(&s2[a.saturating_sub(s1.len())..b - s1.len()]);
        }
    }

    /// The raw ring bytes from `from` to the head (the creating attach gets
    /// everything the fresh shell printed before it connected).
    pub fn raw_since(&self, from: u64) -> Vec<u8> {
        let mut v = Vec::new();
        self.ring_range(from, self.head(), |s| v.extend_from_slice(s));
        v
    }

    /// The mark's absolute offset, if `since` names a mark of THIS holder
    /// instance still in the ring.
    pub fn mark_offset(&self, since: &Since) -> Option<u64> {
        if since.inst != self.inst {
            return None;
        }
        let i = self.marks.binary_search_by_key(&since.mark, |&(id, _)| id).ok()?;
        Some(self.marks[i].1)
    }

    /// Build the reattach image (see the module docs). `since = None` (a
    /// client with no local state) yields everything the ring can rebuild.
    pub fn image(&self, since: Option<&Since>) -> (ImageMeta, Vec<u8>) {
        let t0 = Instant::now();
        // The ring is parsed ONCE; an image over the cap keeps less of the
        // already-built history (and says so) instead of replaying again.
        let (mut meta, mut d, kf_off, cut) = self.replay(since);
        let (hooks, n, hooks_trimmed) = self.hooks_since(cut.unwrap_or(kf_off));
        meta.hooks = n;
        meta.gap |= hooks_trimmed;
        let mut keep = self.cfg.scrollback;
        let out = loop {
            let out = self.assemble(&d, &meta, &hooks, keep < self.cfg.scrollback);
            if out.len() <= self.cfg.image_cap || keep == 0 {
                break out;
            }
            // Too big to send in one attach: keep less history and say so.
            keep /= 2;
            d.grid_mut().update_history(keep);
        };
        meta.gap |= keep < self.cfg.scrollback;
        meta.complete &= keep == self.cfg.scrollback && !hooks_trimmed;
        meta.build_ms = t0.elapsed().as_millis() as u64;
        (meta, out)
    }

    /// The scratch terminal for an image: replayed from the right keyframe,
    /// history cleared at the cut. Returns it with the meta known so far,
    /// the keyframe offset and the cut it honoured.
    fn replay(&self, since: Option<&Since>) -> (ImageMeta, Term<EventProxy>, u64, Option<u64>) {
        #[cfg(test)]
        self.replays.set(self.replays.get() + 1);
        let scrollback = self.cfg.scrollback;
        let found = since.and_then(|s| self.mark_offset(s));
        let cut = found;
        // Asked for one of OUR marks that is no longer here: detached output
        // overflowed the ring — say so instead of pretending it is complete.
        let mut gap = cut.is_none()
            && since.is_some_and(|s| {
                s.inst == self.inst && self.marks.front().is_none_or(|&(id, _)| s.mark < id)
            });
        // Never replay more than `replay_cap`: the newest keyframe at least
        // that far back (the scrollback is full long before it).
        let floor = self.head().saturating_sub(self.cfg.replay_cap);
        let bounded = self.keyframes.iter().rev().find(|k| k.off <= floor);
        let mut kf = match cut {
            Some(c) => self.keyframes.iter().rev().find(|k| k.off <= c).unwrap_or(&self.keyframes[0]),
            None => &self.keyframes[0],
        };
        let mut windowed = false;
        if let Some(b) = bounded {
            if b.off > kf.off {
                windowed = true;
                if cut.is_some_and(|c| c < b.off) {
                    // The mark is still ours and still here (the client's
                    // splice point stays valid), but what lies between it
                    // and the replay start is not in the image: a gap.
                    gap = true;
                }
                kf = b;
            }
        }
        let cut = cut.filter(|&c| c >= kf.off);
        // One line more than the image keeps: a full history then proves
        // lines scrolled out of it (an exact gap test — repaints that never
        // scroll the primary grid count nothing).
        let (mut d, _rx) = new_term(kf.cols, kf.rows, scrollback.saturating_add(1));
        let mut sc = Scratch { p: ImmediateProcessor::new(), g: Ground::new() };
        if let Some((uc, ur, ub)) = &kf.under {
            // The primary screen under the TUI, at the size it was taken.
            d.resize(TermSize::new((*uc).max(2) as usize, (*ur).max(2) as usize));
            sc.p.advance(&mut d, ub);
            d.resize(TermSize::new(kf.cols as usize, kf.rows as usize));
        }
        // (Through the tracker: a keyframe taken inside a string ends by
        // reopening it.)
        sc.feed(&mut d, &kf.bytes);
        // (offset, kind 0 = resize | 1 = cut, cols, rows), in stream order;
        // a cut at the same offset as a resize applies after it.
        let mut evs: Vec<(u64, u8, u16, u16)> = self
            .resizes
            .iter()
            .filter(|&&(o, _, _)| o > kf.off)
            .map(|&(o, c, r)| (o, 0, c, r))
            .collect();
        if let Some(c) = cut {
            evs.push((c, 1, 0, 0));
        }
        evs.sort();
        let mut pos = kf.off;
        for (o, kind, c, r) in evs {
            if o > pos {
                self.ring_range(pos, o, |s| sc.feed(&mut d, s));
                pos = o;
            }
            if kind == 0 {
                d.resize(TermSize::new(c as usize, r as usize));
            } else if serialize::is_alt_screen(&d) {
                // History lives on the primary grid: clear it there and
                // come back to the TUI's frame.
                sc.p.advance(&mut d, b"\x1b[?1049l");
                d.grid_mut().clear_history();
                sc.p.advance(&mut d, b"\x1b[?1049h");
            } else {
                d.grid_mut().clear_history();
            }
        }
        self.ring_range(pos, self.head(), |s| sc.feed(&mut d, s));
        // Some resize that landed before the keyframe window may leave the
        // scratch at a stale size; the live geometry is authoritative.
        if (d.columns() as u16, d.screen_lines() as u16) != (self.cols, self.rows) {
            d.resize(TermSize::new(self.cols as usize, self.rows as usize));
        }
        if serialize::is_alt_screen(&d) {
            sc.p.advance(&mut d, b"\x1b[?1049l");
        }
        // Lines scrolled out of the history the image keeps (only lines the
        // PRIMARY grid scrolled after the cut are in it): elided output is
        // reported, never silent.
        let overflowed = d.grid().history_size() > scrollback;
        if since.is_some() && overflowed {
            gap = true;
        }
        // From the session's first byte: the replay began at the stream's
        // origin (offset 0 — nothing evicted, no window applied) and kept
        // every line it produced.
        let complete = kf.off == 0 && !windowed && !overflowed;
        d.grid_mut().update_history(scrollback);
        let meta = ImageMeta {
            since_found: found.is_some(),
            since_bytes: found.map(|c| self.head() - c).unwrap_or(0),
            hooks: 0,
            gap,
            alt: self.is_alt(),
            build_ms: 0,
            complete,
        };
        (meta, d, kf.off, cut)
    }

    /// The image bytes from a replayed scratch terminal.
    fn assemble(&self, d: &Term<EventProxy>, meta: &ImageMeta, hooks: &[u8], trimmed: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 * 1024);
        out.extend_from_slice(b"\x1b[H\x1b[J");
        if meta.gap || trimmed {
            out.extend_from_slice(
                "\x1b[0;2m── some output from while Pulse was away was not kept (the holder's buffer filled) ──\x1b[0m\r\n"
                    .as_bytes(),
            );
        }
        out.extend(serialize::serialize_term(d, None));
        if meta.alt {
            out.extend_from_slice(b"\x1b[?1049h");
            out.extend(screen_state(&self.mirror, self.ground.margins()));
        } else {
            // Margins, origin mode and the live pen: output arriving right
            // after the image must render exactly as it would have.
            out.extend(self.trailer());
        }
        out.extend_from_slice(hooks);
        out
    }

    /// After a primary-screen image: the scroll margins, origin mode and
    /// pen the mirror is in (serialize_term ends with a reset pen and full
    /// margins).
    fn trailer(&self) -> Vec<u8> {
        let mut v = Vec::new();
        let origin = self.mirror.mode().contains(TermMode::ORIGIN);
        if let Some((top, bottom)) = self.ground.margins() {
            // As the app sent it: the receiving terminal clamps the bottom
            // to its screen exactly as the mirror did.
            if top < bottom {
                v.extend_from_slice(format!("\x1b[{top};{bottom}r").as_bytes());
            }
        }
        if self.ground.margins().is_some() || origin {
            let cur = self.mirror.grid().cursor.point;
            let top = self.ground.margins().map_or(1, |m| m.0);
            let row = cur.line.0.max(0) as u16 + 1;
            let row = if origin { row.saturating_sub(top - 1).max(1) } else { row };
            if origin {
                v.extend_from_slice(b"\x1b[?6h");
            }
            v.extend_from_slice(format!("\x1b[{row};{}H", cur.column.0 + 1).as_bytes());
        }
        v.extend(pen_sgr(&self.mirror));
        v
    }

    /// Integration-hook OSCs seen at or after `from`, in stream order — at
    /// most `HOOKS_CAP` bytes of them, the NEWEST kept (true = some older
    /// ones were dropped).
    pub fn hooks_since(&self, from: u64) -> (Vec<u8>, u32, bool) {
        let mut col = OscCollect::default();
        let mut kept: VecDeque<Vec<u8>> = VecDeque::new();
        let mut size = 0usize;
        let mut trimmed = false;
        self.ring_range(from, self.head(), |s| {
            col.feed(s, |body| {
                if is_redeliverable(body) {
                    let mut h = Vec::with_capacity(body.len() + 3);
                    h.extend_from_slice(b"\x1b]");
                    h.extend_from_slice(body);
                    h.push(0x07);
                    size += h.len();
                    kept.push_back(h);
                    while size > HOOKS_CAP {
                        if let Some(old) = kept.pop_front() {
                            size -= old.len();
                            trimmed = true;
                        }
                    }
                }
            })
        });
        let n = kept.len() as u32;
        (kept.into_iter().flatten().collect(), n, trimmed)
    }

    /// The mirror's visible screen as plain text (trailing blanks trimmed).
    pub fn screen_text(&self) -> String {
        screen_text(&self.mirror)
    }

    /// The pid-independent state summary `ls` reports.
    pub fn summary(&self) -> (u16, u16, bool, u64, usize) {
        (self.cols, self.rows, self.is_alt(), self.head(), self.marks.len())
    }
}

pub fn screen_text(t: &Term<EventProxy>) -> String {
    let g = t.grid();
    let mut s = String::new();
    for l in 0..g.screen_lines() as i32 {
        let row = &g[Line(l)];
        let mut line: String = (0..g.columns()).map(|c| row[Column(c)].c).collect();
        line.truncate(line.trim_end().len());
        s.push_str(&line);
        s.push('\n');
    }
    s
}

/// Render a byte stream through a fresh terminal: (scrollback + screen
/// lines, screen lines). The harness and the tests compare a client's view
/// with the holder's through this.
pub fn render(bytes: &[u8], cols: u16, rows: u16) -> (Vec<String>, String) {
    let (mut t, _rx) = new_term(cols, rows, 1_000_000);
    let mut p = ImmediateProcessor::new();
    p.advance(&mut t, bytes);
    let g = t.grid();
    let mut all = Vec::new();
    for l in -(g.history_size() as i32)..g.screen_lines() as i32 {
        let row = &g[Line(l)];
        let mut line: String = (0..g.columns()).map(|c| row[Column(c)].c).collect();
        line.truncate(line.trim_end().len());
        all.push(line);
    }
    (all, screen_text(&t))
}

/// The local side of the splice, as a pure function (the daemon does the
/// same on its journal file): keep `journal[..mark_end]`, leave the alt
/// screen if the kept stream is inside one, erase the visible screen, then
/// everything the new connection delivered after its `hattach`.
pub fn splice(journal_to_mark: &[u8], kept_in_alt: bool, after_hattach: &[u8]) -> Vec<u8> {
    let mut v = journal_to_mark.to_vec();
    v.extend_from_slice(&splice_prefix(kept_in_alt));
    v.extend_from_slice(after_hattach);
    v
}

/// Does this stream leave its terminal on the alternate screen? (The local
/// side tracks the same thing incrementally with a `Ground` per session.)
pub fn ends_in_alt(stream: &[u8]) -> bool {
    let mut g = Ground::new();
    g.feed(stream);
    g.in_alt()
}

/// The bytes the LOCAL side inserts at the splice point.
pub fn splice_prefix(kept_in_alt: bool) -> Vec<u8> {
    let mut v = Vec::new();
    if kept_in_alt {
        v.extend_from_slice(b"\x1b[?1049l");
    }
    v.extend_from_slice(b"\x1b[H\x1b[J");
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOK: &str = "htok0001";

    /// A client: journals everything it receives and remembers its marks.
    struct Client {
        journal: Vec<u8>,
        /// (mark id, journal offset just past it)
        last_mark: Option<(u64, usize)>,
    }

    impl Client {
        fn new() -> Self {
            Self { journal: Vec::new(), last_mark: None }
        }
        fn recv(&mut self, bytes: &[u8]) {
            self.journal.extend_from_slice(bytes);
            // Find marks in what we have.
            let pat = format!("\x1b]7717;{TOK};hmark;");
            let mut i = 0;
            while let Some(k) = memchr::memmem::find(&self.journal[i..], pat.as_bytes()) {
                let s = i + k;
                let e = s + self.journal[s..].iter().position(|&b| b == 7).unwrap() + 1;
                let hexs = std::str::from_utf8(&self.journal[s + pat.len()..e - 1]).unwrap();
                let json = crate::unhex(hexs).unwrap();
                let m: verbs::MarkInfo = serde_json::from_slice(&json).unwrap();
                self.last_mark = Some((m.m, e));
                i = e;
            }
        }
    }

    /// Feed `out` through the engine as the holder would while attached:
    /// output, then marks when due.
    fn pump(e: &mut Engine, c: Option<&mut Client>, out: &[u8]) {
        // The holder's own policy: marks only while attached, by size.
        let want = c.is_some() && e.since_mark() + out.len() >= e.cfg.mark_every;
        let (sent, _) = e.ingest_with_mark(out, want, TOK);
        if let Some(c) = c {
            c.recv(&sent);
        }
    }

    fn reattach(e: &Engine, c: &Client) -> Vec<u8> {
        let (mid, end) = c.last_mark.expect("a mark was journaled");
        let since = Since { inst: e.inst().into(), mark: mid };
        let (meta, img) = e.image(Some(&since));
        assert!(meta.since_found);
        // Pulse journaled up to (at least) the mark; anything after it is
        // superseded — including bytes a power cut left half-written.
        let kept = &c.journal[..end];
        splice(kept, ends_in_alt(kept), &img)
    }

    fn numbered(text: &[String], prefix: &str) -> Vec<u64> {
        text.iter()
            .filter_map(|l| l.strip_prefix(prefix))
            .filter_map(|n| n.trim().parse().ok())
            .collect()
    }

    /// INVARIANT 3 (holder half): output produced while detached reaches the
    /// spliced journal with no gaps and no duplicates.
    #[test]
    fn detached_output_splices_gaplessly() {
        let mut e = Engine::new(80, 24, "ab01".into(), Config { mark_every: 256, ..Default::default() });
        let mut c = Client::new();
        for i in 1..=300 {
            pump(&mut e, Some(&mut c), format!("line {i}\r\n").as_bytes());
        }
        // The link dies: the client got some bytes past its last mark that
        // the splice must supersede (and that a power cut may have mangled).
        c.journal.extend_from_slice(b"line 301\r\nline 30");
        // Detached: the holder keeps running.
        for i in 301..=1200 {
            pump(&mut e, None, format!("line {i}\r\n").as_bytes());
        }
        let spliced = reattach(&e, &c);
        let (all, screen) = render(&spliced, 80, 24);
        let nums = numbered(&all, "line ");
        assert_eq!(nums, (1..=1200).collect::<Vec<_>>(), "every line exactly once, in order");
        assert_eq!(screen, e.screen_text(), "local screen == holder mirror");
    }

    /// The same through a keyframe/eviction-heavy configuration: the cut is
    /// replayed from the nearest keyframe, not from byte 0.
    #[test]
    fn splice_is_exact_from_a_keyframe() {
        let cfg = Config { ring_cap: 64 << 10, kf_every: 8 << 10, mark_every: 512, scrollback: 10_000, ..Config::default() };
        let mut e = Engine::new(100, 30, "cd02".into(), cfg);
        let mut c = Client::new();
        for i in 1..=4000 {
            pump(&mut e, Some(&mut c), format!("\x1b[3{}mrow {i}\x1b[0m\r\n", i % 8).as_bytes());
        }
        assert!(e.ring_start() > 0, "test setup: the ring must have evicted");
        assert!(e.keyframes() > 1);
        for i in 4001..=4300 {
            pump(&mut e, None, format!("row {i}\r\n").as_bytes());
        }
        let spliced = reattach(&e, &c);
        let (all, screen) = render(&spliced, 100, 30);
        assert_eq!(numbered(&all, "row "), (1..=4300).collect::<Vec<_>>());
        assert_eq!(screen, e.screen_text());
    }

    /// A claude-style primary-screen renderer (erase the previous frame with
    /// ESC[2K ESC[1A, static lines accumulating above) across a detach: each
    /// static line exactly once, only the live frame visible.
    #[test]
    fn ink_renderer_reattaches_exactly() {
        let mut e = Engine::new(80, 24, "ef03".into(), Config { mark_every: 300, ..Default::default() });
        let mut c = Client::new();
        let mut prev = 0;
        let mut frame = |n: u32, e: &mut Engine, c: Option<&mut Client>| {
            let mut s = String::new();
            for _ in 0..prev {
                s.push_str("\x1b[2K\x1b[1A");
            }
            if prev > 0 {
                s.push_str("\x1b[2K\x1b[G");
            }
            if n.is_multiple_of(10) {
                s.push_str(&format!("static line {}\r\n", n / 10));
            }
            s.push_str(&format!("\x1b[36m* Thinking {n}\x1b[0m\r\n  step {n}\r\n\x1b[7m> composer\x1b[0m"));
            prev = 2;
            pump(e, c, s.as_bytes());
        };
        for n in 1..=200 {
            frame(n, &mut e, Some(&mut c));
        }
        for n in 201..=700 {
            frame(n, &mut e, None);
        }
        let spliced = reattach(&e, &c);
        let (all, screen) = render(&spliced, 80, 24);
        assert_eq!(numbered(&all, "static line "), (1..=70).collect::<Vec<_>>());
        assert_eq!(screen, e.screen_text());
        // A client with NO local state (new machine) gets the same static
        // history from the ring.
        let (meta, fresh) = e.image(None);
        assert!(!meta.since_found && !meta.gap);
        let (all, screen2) = render(&fresh, 80, 24);
        assert_eq!(numbered(&all, "static line "), (1..=70).collect::<Vec<_>>());
        assert_eq!(screen2, e.screen_text());
    }

    /// A full-screen TUI on the alternate screen, reattached at a different
    /// size: the image re-creates the primary underlay AND the live frame.
    #[test]
    fn alt_screen_tui_reattaches_at_a_new_size() {
        let mut e = Engine::new(120, 35, "aa04".into(), Config { mark_every: 200, ..Default::default() });
        let mut c = Client::new();
        pump(&mut e, Some(&mut c), b"root@rig:~# top\r\n");
        pump(&mut e, Some(&mut c), b"\x1b[?1049h\x1b[?25l");
        for f in 0..50 {
            pump(
                &mut e,
                Some(&mut c),
                format!("\x1b[1;1Hframe {f:04}\x1b[K\x1b[5;10Hcpu {}%\x1b[K", f % 100).as_bytes(),
            );
        }
        for f in 50..400 {
            pump(&mut e, None, format!("\x1b[1;1Hframe {f:04}\x1b[K\x1b[5;10Hcpu {}%\x1b[K", f % 100).as_bytes());
        }
        e.resize(100, 30);
        pump(&mut e, None, b"\x1b[1;1Hframe 0400\x1b[K");
        let spliced = reattach(&e, &c);
        let (_, screen) = render(&spliced, 100, 30);
        assert_eq!(screen, e.screen_text(), "rendered at 100x30 == holder mirror");
        assert!(screen.starts_with("frame 0400"));
        // Leaving the TUI reveals the primary underlay.
        let mut tail = spliced.clone();
        tail.extend_from_slice(b"\x1b[?1049l");
        let (all, _) = render(&tail, 100, 30);
        assert!(all.iter().any(|l| l.contains("root@rig:~# top")), "primary underlay survives");
    }

    /// Hooks fired while detached are re-delivered after the image, in
    /// order; the holder's own verbs never are.
    #[test]
    fn hooks_fired_while_detached_are_redelivered() {
        let mut e = Engine::new(80, 24, "bb05".into(), Config { mark_every: 64, ..Default::default() });
        let mut c = Client::new();
        pump(&mut e, Some(&mut c), b"\x1b]7717;shelltok;pre;7b7d\x07$ ");
        pump(&mut e, Some(&mut c), &[b'x'; 80]);
        assert!(c.last_mark.is_some());
        let det = b"\x1b]7717;shelltok;exec;7b7d\x07DETACHED-WORK\r\n\x1b]7717;shelltok;pre;7b2265223a307d\x07\x1b]9;9;/tmp\x07\x1b]133;A\x1b\\$ ";
        pump(&mut e, None, det);
        let spliced = reattach(&e, &c);
        let img = &spliced[c.last_mark.unwrap().1..];
        let exec = memchr::memmem::find(img, b"7717;shelltok;exec").unwrap();
        let pre = memchr::memmem::find(img, b"7717;shelltok;pre;7b2265223a307d").unwrap();
        let cwd = memchr::memmem::find(img, b"\x1b]9;9;/tmp\x07").unwrap();
        let a = memchr::memmem::find(img, b"\x1b]133;A\x07").unwrap();
        let work = memchr::memmem::find(img, b"DETACHED-WORK").unwrap();
        assert!(work < exec && exec < pre && pre < cwd && cwd < a, "image first, hooks in order");
        assert!(memchr::memmem::find(img, b";hmark;").is_none(), "holder verbs are never re-delivered");
    }


    /// Round 1 (#2): a stray unterminated OSC followed by plain output can
    /// not grow the ring past its ceiling — the HARD cap holds even before
    /// the string is long enough to be aborted.
    #[test]
    fn ring_is_capped_off_ground() {
        let cfg = Config { ring_cap: 16 << 10, kf_every: 4 << 10, mark_every: 256, ..Config::default() };
        let mut e = Engine::new(80, 24, "cap1".into(), cfg);
        e.ingest(b"before\r\n\x1b]0;stray title, never terminated ");
        for i in 0..2000 {
            e.ingest(format!("plain log line {i}\r\n").as_bytes());
            assert!(e.footprint() <= (16 << 10) + (16 << 10) / 8 + 64, "footprint {} at {i}", e.footprint());
        }
    }

    /// Round 2 (Opus-B N2): a long legitimate string (an inline image) gets
    /// no mark inside it, however long — the client would end the string at
    /// the mark's ESC and print the rest of the payload as text.
    #[test]
    fn long_strings_get_no_marks_inside() {
        let cfg = Config { mark_every: 1024, ..Config::default() };
        let mut e = Engine::new(80, 24, "img1".into(), cfg);
        let mut client = Vec::new();
        let (s, _) = e.ingest_with_mark(b"prompt$ imgcat x\r\n\x1b]1337;File=inline=1:", true, TOK);
        client.extend(s);
        for _ in 0..75 {
            let (s, marked) = e.ingest_with_mark(&[b'A'; 4096], true, TOK);
            assert!(!marked, "a mark inside the string");
            client.extend(s);
        }
        let (s, marked) = e.ingest_with_mark(b"\x07\r\nafter the image\r\n", true, TOK);
        client.extend(s);
        assert!(marked, "marks resume after the terminator");
        let (all, _) = render(&client, 80, 24);
        assert!(!all.iter().any(|l| l.contains("AAAA")), "payload rendered as text");
        assert!(all.iter().any(|l| l.contains("after the image")));
    }

    /// Round 2 (Neon-1 N6, Opus-B N2): the mirror, the ring and every image
    /// read the stream alike — inside a stray string that never ends, after
    /// its terminator, and across the hard ceiling's off-ground reset.
    #[test]
    fn image_agrees_with_the_mirror_around_stray_strings() {
        for (ring_cap, ending) in [(48 << 20, &b""[..]), (48 << 20, &b"\x07prompt$ "[..]), (16 << 10, &b""[..]), (16 << 10, &b"\x07prompt$ "[..])] {
            let cfg = Config { ring_cap, kf_every: 4 << 10, ..Config::default() };
            let mut e = Engine::new(60, 12, "str1".into(), cfg);
            e.ingest(b"before\r\n\x1b]0;stray title, never terminated ");
            for i in 0..3000 {
                e.ingest(format!("plain log line {i}\r\n").as_bytes());
            }
            e.ingest(ending);
            let (_, img) = e.image(None);
            let (_, screen) = render(&img, 60, 12);
            assert_eq!(screen, e.screen_text(), "ring {ring_cap} ending {ending:?}");
            if !ending.is_empty() {
                assert!(screen.contains("prompt$"));
            }
        }
    }

    /// Apply `probe` to the engine's mirror AND to a terminal that replayed
    /// the engine's image: the screens must stay identical (the image
    /// carries every state output depends on, margins included).
    fn image_then_probe_matches(e: &mut Engine, probe: &[u8]) -> (String, String) {
        let (cols, rows) = e.size();
        let (_, img) = e.image(None);
        let (mut t, _rx) = new_term(cols, rows, 100);
        let mut p = ImmediateProcessor::new();
        p.advance(&mut t, &img);
        p.advance(&mut t, probe);
        e.ingest(probe);
        (screen_text(&t), e.screen_text())
    }

    /// Round 2 (Neon-1 N2): DECSTBM forms the mirror ignores (empty region,
    /// DECCARA, private, three params) must not change what the image
    /// re-asserts — and margins an alt-screen app left set stay set, as on
    /// the live terminal (alacritty and xterm keep them across ?1049l).
    #[test]
    fn image_reasserts_exactly_the_mirrors_margins() {
        let probe = b"\x1b[12;1Hx\nx\nx\nx\nx\nx\nEND";
        for setup in [
            &b"\x1b[2;8r\x1b[8;5r"[..],
            b"\x1b[2;8r\x1b[1;1;12;40;0$r",
            b"\x1b[2;8r\x1b[3;6$r",
            b"\x1b[2;8r\x1b[?5r",
            b"\x1b[2;8r\x1b[3;4;5r",
            b"\x1b[?1049h\x1b[1;10rTUI\x1b[?1049l",
            // Round 3 (Neon-1 R3-4): alacritty judges the RAW bottom (top <
            // bottom on the values as sent) and only then clamps it to the
            // screen — so `12;20r` on 15 rows is a valid 12..15 region and
            // `15;20r` a valid one-line one; the image must agree.
            b"\x1b[2;8r\x1b[15;20r",
            b"\x1b[2;8r\x1b[12;20r",
        ] {
            let mut e = Engine::new(40, 12, "mrg1".into(), Config::default());
            for i in 0..12 {
                e.ingest(format!("row {i}\r\n").as_bytes());
            }
            e.ingest(setup);
            let (img_view, mirror) = image_then_probe_matches(&mut e, probe);
            assert_eq!(img_view, mirror, "setup {setup:?}");
        }
    }

    /// Round 2 (Neon-1 N4): a mark older than the replay window is still
    /// FOUND (the client's splice point stays valid) — the image reports the
    /// part it could not replay as a gap instead of pretending no mark.
    #[test]
    fn replay_window_keeps_the_mark_found() {
        let cfg = Config { mark_every: 256, kf_every: 4 << 10, replay_cap: 64 << 10, ..Config::default() };
        let mut e = Engine::new(80, 24, "rcap".into(), cfg);
        let mut c = Client::new();
        for i in 0..100 {
            pump(&mut e, Some(&mut c), format!("attached {i}\r\n").as_bytes());
        }
        let (mid, _) = c.last_mark.unwrap();
        for i in 0..20_000 {
            pump(&mut e, None, format!("detached line {i}\r\n").as_bytes());
        }
        let (meta, img) = e.image(Some(&Since { inst: "rcap".into(), mark: mid }));
        assert!(meta.since_found, "the mark is in the ring: found");
        assert!(meta.gap, "the unreplayed part is a gap");
        assert!(meta.since_bytes > 64 << 10);
        let (all, _) = render(&img, 80, 24);
        assert!(all.iter().any(|l| l == "detached line 19999"));
    }

    /// Round 3 (D1): an image asked for WITHOUT a mark says whether it
    /// rebuilds the session from its first byte. It does only when nothing
    /// was dropped: not when history scrolled past what the image keeps,
    /// not when the ring evicted the start, not when the replay window cut
    /// it, not when it was trimmed for size.
    #[test]
    fn an_image_without_a_mark_reports_its_coverage() {
        let small = Config { scrollback: 200, ..Config::default() };
        let mut e = Engine::new(80, 24, "cov".into(), small.clone());
        for i in 0..50 {
            pump(&mut e, None, format!("line {i}\r\n").as_bytes());
        }
        assert!(e.image(None).0.complete, "everything since the first byte is in it");
        // History beyond what the image keeps.
        for i in 0..500 {
            pump(&mut e, None, format!("more {i}\r\n").as_bytes());
        }
        let (meta, _) = e.image(None);
        assert!(!meta.complete, "the first lines scrolled out of the image's history");
        assert!(!meta.gap, "(gap stays relative to a mark: none was asked for)");
        // The ring evicted the start.
        let tiny_ring = Config { ring_cap: 8 << 10, kf_every: 1 << 10, scrollback: 100_000, ..Config::default() };
        let mut e = Engine::new(80, 24, "evict".into(), tiny_ring);
        for i in 0..2000 {
            pump(&mut e, None, format!("evicted {i}\r\n").as_bytes());
        }
        assert!(!e.image(None).0.complete, "the ring no longer holds the first byte");
        // The replay window.
        let window = Config { replay_cap: 4 << 10, kf_every: 1 << 10, scrollback: 100_000, ..Config::default() };
        let mut e = Engine::new(80, 24, "win".into(), window);
        for i in 0..2000 {
            pump(&mut e, None, format!("windowed {i}\r\n").as_bytes());
        }
        assert!(!e.image(None).0.complete, "the replay started after the first byte");
        // Trimmed for size.
        let capped = Config { image_cap: 8 << 10, scrollback: 100_000, ..Config::default() };
        let mut e = Engine::new(80, 24, "cap".into(), capped);
        for i in 0..2000 {
            pump(&mut e, None, format!("trimmed {i}\r\n").as_bytes());
        }
        assert!(!e.image(None).0.complete, "history trimmed to fit the image cap");
    }

    /// Round 2 (Neon-1 N4): an image over the cap is cut down from ONE
    /// replay of the ring, never re-parsed per halving step.
    #[test]
    fn an_oversized_image_parses_the_ring_once() {
        let cfg = Config { image_cap: 64 << 10, ..Config::default() };
        let mut e = Engine::new(160, 40, "once".into(), cfg);
        for i in 0..3000 {
            e.ingest(format!("{} {i}\r\n", "#".repeat(140)).as_bytes());
        }
        let (meta, img) = e.image(None);
        assert!(img.len() <= 64 << 10 && meta.gap);
        assert_eq!(e.replays.get(), 1, "the ring was replayed {} times", e.replays.get());
    }

    /// Round 2 (Neon-1 N7): repaints that never scroll the primary grid —
    /// an Ink renderer's cursor-up redraws, a full-screen TUI — are not
    /// lost history and never raise a false gap.
    #[test]
    fn repaints_are_not_a_gap() {
        let cfg = Config { mark_every: 64, scrollback: 50, ..Config::default() };
        for frame in [
            "\x1b[2K\x1b[1A\x1b[2K\x1b[1A\x1b[2K\x1b[G* thinking {i}\n  step {i}\n> composer",
            "\x1b[H\x1b[2Jtop frame {i}\n\n\n\nmore\n",
        ] {
            let mut e = Engine::new(80, 24, "ink2".into(), cfg.clone());
            let mut c = Client::new();
            for i in 0..30 {
                pump(&mut e, Some(&mut c), format!("attached {i}\r\n").as_bytes());
            }
            if frame.starts_with("\x1b[H") {
                pump(&mut e, Some(&mut c), b"\x1b[?1049h");
            } else {
                pump(&mut e, Some(&mut c), b"* thinking\n  step\n> composer");
            }
            let (mid, _) = c.last_mark.unwrap();
            for i in 0..3000 {
                pump(&mut e, None, frame.replace("{i}", &i.to_string()).as_bytes());
            }
            let (meta, _) = e.image(Some(&Since { inst: "ink2".into(), mark: mid }));
            assert!(!meta.gap, "{frame:?}: 3000 repaints are not elided history");
        }
    }

    /// Each query's answer is a separate entry (the holder retires them one
    /// by one as the attached terminal answers).
    #[test]
    fn replies_are_listed_per_query() {
        let mut e = Engine::new(80, 24, "q2".into(), Config::default());
        e.ingest(b"abc\x1b[6n\x1b[c");
        let list = e.take_reply_list();
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!(list[0], b"\x1b[1;4R");
        assert!(list[1].starts_with(b"\x1b[?") && list[1].ends_with(b"c"));
    }

    /// R16 (A5, Astra 10): the mirror owes DA3 and DECRQSS too — answered in
    /// the order the program asked, between the alacritty mirror's own
    /// answers (a CPR before, a DA1 between, a DSR after), also when a query
    /// is split across output chunks. R15's engine produced neither: a
    /// program waiting on one across a disconnect waited forever.
    #[test]
    fn da3_and_decrqss_are_answered_in_query_order() {
        let mut e = Engine::new(80, 24, "q3".into(), Config::default());
        e.ingest(b"abc\x1b[6n\x1b[=c\x1b[c\x1bP$q");
        e.ingest(b"m\x1b\\\x1b[5n");
        let list = e.take_reply_list();
        assert_eq!(list.len(), 5, "{list:?}");
        assert_eq!(list[0], b"\x1b[1;4R");
        assert_eq!(list[1], crate::replies::DA3_ANSWER);
        assert!(list[2].starts_with(b"\x1b[?") && list[2].ends_with(b"c"), "{:?}", list[2]);
        assert_eq!(list[3], crate::replies::DECRQSS_ANSWER);
        assert_eq!(list[4], b"\x1b[0n");
        assert!(list.iter().all(|r| crate::replies::key_of(r).is_some_and(|k| k.required())), "every one of them is required");
        assert!(e.take_reply_list().is_empty(), "each owed once");
    }

    /// Round 1 (#24): margins, origin mode and the pen survive both a
    /// keyframe and the image — output right after a reattach lands where
    /// (and how) it would have.
    #[test]
    fn image_keeps_margins_origin_and_pen() {
        let cfg = Config { kf_every: 64, ..Config::default() };
        let mut e = Engine::new(40, 12, "pen1".into(), cfg);
        for i in 0..12 {
            e.ingest(format!("row {i}\r\n").as_bytes());
        }
        e.ingest(b"\x1b[3;9r\x1b[?6h\x1b[2;5H\x1b[1;31m");
        for _ in 0..3 {
            e.ingest(b"\x1b7\x1b8"); // pass a keyframe boundary at ground
        }
        let (_, img) = e.image(None);
        let (mut t, _rx) = new_term(40, 12, 100);
        let mut p = ImmediateProcessor::new();
        p.advance(&mut t, &img);
        assert!(t.mode().contains(TermMode::ORIGIN), "origin mode restored");
        assert_eq!(t.grid().cursor.point, e.mirror.grid().cursor.point, "cursor restored under DECOM");
        p.advance(&mut t, b"\x1b[20;1H");
        // Under DECOM with margins 3..9, row 20 clamps to the bottom margin.
        assert_eq!(t.grid().cursor.point.line.0, 8, "scroll margins restored");
        let pen = &t.grid().cursor.template;
        assert!(pen.flags.contains(Flags::BOLD) && pen.fg == Color::Named(alacritty_terminal::vte::ansi::NamedColor::Red), "pen restored");
    }

    /// Round 1 (#24): output that scrolled past the scrollback while
    /// detached is reported as a gap, not silently elided.
    #[test]
    fn elided_scrollback_is_a_gap() {
        let cfg = Config { mark_every: 64, scrollback: 50, ..Config::default() };
        let mut e = Engine::new(80, 24, "gap1".into(), cfg);
        let mut c = Client::new();
        for i in 0..40 {
            pump(&mut e, Some(&mut c), format!("attached {i}\r\n").as_bytes());
        }
        let (mid, _) = c.last_mark.unwrap();
        for i in 0..20 {
            pump(&mut e, None, format!("d {i}\r\n").as_bytes());
        }
        let (meta, _) = e.image(Some(&Since { inst: "gap1".into(), mark: mid }));
        assert!(!meta.gap, "a little detached output fits");
        for i in 0..500 {
            pump(&mut e, None, format!("detached {i}\r\n").as_bytes());
        }
        let (meta, _) = e.image(Some(&Since { inst: "gap1".into(), mark: mid }));
        assert!(meta.gap, "500 lines through a 50-line scrollback is a gap");
    }

    /// Round 1 (#3): an image never exceeds the cap; history is cut and
    /// the gap reported instead. Hooks re-delivery is bounded too.
    #[test]
    fn image_and_hooks_are_bounded() {
        let cfg = Config { image_cap: 512 << 10, ..Config::default() };
        let mut e = Engine::new(160, 40, "big1".into(), cfg);
        for i in 0..3000 {
            let line: String = (0..150).map(|c| format!("\x1b[38;2;{};{};{}m#", (i + c) % 255, c, i % 255)).collect();
            e.ingest(format!("{line}\r\n").as_bytes());
        }
        let (meta, img) = e.image(None);
        assert!(img.len() <= 512 << 10, "image {} bytes", img.len());
        assert!(meta.gap);
        let mut h = Engine::new(80, 24, "hk1".into(), Config::default());
        for i in 0..40_000 {
            h.ingest(format!("\x1b]7717;tok;pre;{i:064x}\x07").as_bytes());
        }
        let (hooks, n, trimmed) = h.hooks_since(0);
        assert!(hooks.len() <= HOOKS_CAP && trimmed && n > 0);
    }

    /// Round 1 (#24): the primary screen under a TUI is replayed at the size
    /// it was captured, so a resize while the TUI was up does not crush it.
    #[test]
    fn underlay_survives_a_resize_in_alt() {
        let cfg = Config { kf_every: 32, ..Config::default() };
        let mut e = Engine::new(40, 20, "und1".into(), cfg);
        for i in 0..20 {
            e.ingest(format!("primary {i}\r\n").as_bytes());
        }
        e.ingest(b"\x1b[?1049h\x1b[2Jtui");
        e.resize(40, 14);
        for _ in 0..20 {
            e.ingest(b"\x1b[Htui"); // keyframes while in alt, at the new size
        }
        // A client checkpoint AFTER those keyframes: the image then replays
        // from the alt keyframe — through its underlay.
        let mark = e.mark("tok");
        let mid = {
            let hexs = std::str::from_utf8(&mark).unwrap().split(";hmark;").nth(1).unwrap().trim_end_matches('\x07');
            serde_json::from_slice::<verbs::MarkInfo>(&crate::unhex(hexs).unwrap()).unwrap().m
        };
        e.ingest(b"\x1b[?1049l");
        let (meta, img) = e.image(Some(&Since { inst: "und1".into(), mark: mid }));
        assert!(meta.since_found);
        let (lines, _) = render(&img, 40, 14);
        let mirror = e.screen_text();
        let want: Vec<&str> = mirror.lines().filter(|l| l.starts_with("primary")).collect();
        assert!(!want.is_empty());
        for w in &want {
            assert!(lines.iter().any(|l| l == w), "{w:?} missing from the image");
        }
    }

    /// Round 1 (#4): sizes from the wire are clamped before allocation.
    #[test]
    fn sizes_are_clamped() {
        assert_eq!(clamp_size(65535, 65535), (MAX_COLS, MAX_ROWS));
        assert_eq!(clamp_size(0, 1), (2, 2));
        let mut e = Engine::new(65535, 65535, "clamp".into(), Config::default());
        assert_eq!(e.size(), (MAX_COLS, MAX_ROWS));
        e.resize(0, 1);
        assert_eq!(e.size(), (2, 2));
    }

    /// Detached output beyond the ring: the image says so instead of
    /// pretending to be complete.
    #[test]
    fn ring_overflow_is_reported_honestly() {
        let cfg = Config { ring_cap: 16 << 10, kf_every: 4 << 10, mark_every: 256, ..Config::default() };
        let mut e = Engine::new(80, 24, "cc06".into(), cfg);
        let mut c = Client::new();
        for i in 0..200 {
            pump(&mut e, Some(&mut c), format!("a{i}\r\n").as_bytes());
        }
        for i in 0..20_000 {
            pump(&mut e, None, format!("detached {i}\r\n").as_bytes());
        }
        let (mid, _) = c.last_mark.unwrap();
        let (meta, img) = e.image(Some(&Since { inst: "cc06".into(), mark: mid }));
        assert!(meta.gap && !meta.since_found);
        assert!(memchr::memmem::find(&img, "was not kept".as_bytes()).is_some());
        // A mark of ANOTHER holder instance is "unknown", not a gap.
        let (meta, _) = e.image(Some(&Since { inst: "ffff".into(), mark: mid }));
        assert!(!meta.gap && !meta.since_found);
    }

    /// Exactly one responder: the mirror produces DSR answers (the holder
    /// writes them only while detached).
    #[test]
    fn mirror_answers_dsr() {
        let mut e = Engine::new(80, 24, "dd07".into(), Config::default());
        e.ingest(b"abc\x1b[6n");
        assert_eq!(e.take_replies(), b"\x1b[1;4R");
        assert!(e.take_replies().is_empty(), "drained");
    }

    /// Marks are only ever placed at VT ground: a mark due mid-sequence
    /// waits.
    #[test]
    fn marks_wait_for_ground() {
        let mut e = Engine::new(80, 24, "ee08".into(), Config { mark_every: 4, ..Default::default() });
        e.ingest(b"hello \x1b]0;tit");
        assert!(!e.mark_due(), "inside an OSC");
        e.ingest(b"le\x07");
        assert!(e.mark_due());
        e.ingest("日".as_bytes().split_at(1).0);
        assert!(!e.mark_due(), "mid-UTF-8");
    }

    /// ConPTY defers the scroll a bottom-row line feed causes until the new
    /// row is painted — a mark there would splice against a client screen
    /// one line behind ours (the field-found lost line). Never mark there.
    #[test]
    fn no_mark_on_a_freshly_scrolled_blank_bottom_row() {
        let mut e = Engine::new(20, 3, "ff09".into(), Config { mark_every: 1, ..Default::default() });
        e.ingest(b"a\r\n");
        assert!(e.mark_safe(), "not on the bottom row yet");
        e.ingest(b"b\r\nc\r\n");
        assert!(!e.mark_safe(), "a fresh blank bottom row after a scroll");
        e.ingest(b"line 4");
        assert!(e.mark_safe(), "painted: both sides agree");
        e.ingest(b"\r\n");
        let (out, marked) = e.ingest_with_mark(b"line 5\r\n", true, TOK);
        assert!(marked, "placed before the trailing newline");
        let m = memchr::memmem::find(&out, b";hmark;").unwrap();
        assert!(out[..m].ends_with(b"line 5\x1b]7717;htok0001"), "{:?}", String::from_utf8_lossy(&out));
        assert!(out.ends_with(b"\x07\r\n"));
        e.ingest(b"\x1b[?1049h\r\n\r\n\r\n");
        assert!(e.mark_safe(), "the alt screen has no scrollback to disagree about");
    }

    /// The local splice leaves an alternate screen the kept journal is in.
    #[test]
    fn splice_prefix_leaves_alt() {
        assert_eq!(splice_prefix(false), b"\x1b[H\x1b[J");
        assert_eq!(splice_prefix(true), b"\x1b[?1049l\x1b[H\x1b[J");
    }
}
