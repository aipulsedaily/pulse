//! VT ground-state tracking for mark and keyframe safety.
//!
//! A holder mark (`OSC 7717;…;hmark`) is spliced INTO the application's byte
//! stream, and a keyframe snapshots the mirror at a byte offset the scratch
//! replay later resumes from. Both are only correct at VT "ground": not
//! inside an escape sequence or a control string, and not in the middle of a
//! UTF-8 character. This scanner follows the same state machine shape vte
//! uses (CAN/SUB abort, ESC inside a string starts a new sequence, BEL ends
//! OSC only), and additionally reports where an alternate-screen ENTER takes
//! effect, so the engine can snapshot the primary screen right before it.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum St {
    #[default]
    Ground,
    Esc,
    EscInter,
    Csi,
    /// OSC body: ends at BEL or ST.
    Osc,
    /// DCS / SOS / PM / APC body: ends at ST only.
    Str,
    /// ESC seen inside a string: `\` completes ST, anything else starts a
    /// new escape sequence (vte semantics).
    StrEsc,
}

/// Max CSI parameter bytes kept for the alt-screen check (longer parameter
/// strings are never an alt-screen switch).
const PARAM_CAP: usize = 32;

// No length cap on string bodies: a long legitimate OSC/DCS (an inline
// image, an OSC 52 copy) is ONE string for every terminal that reads the
// stream, so no mark or keyframe may ever land inside it, and the mirror
// must read it exactly as the client does. The ring's memory is bounded by
// the engine's hard ceiling, not by giving up on the string.

/// OSC body bytes a holder-side PARSER is given at most (`skips` reports
/// the rest). vte buffers an OSC body in full until its terminator; past
/// this, the bytes cannot change the screen (a title, a colour, a clipboard
/// payload), so the mirror and image replays leave them out — the parser
/// stays inside the same string and ends it at the same byte, holding at
/// most this much.
pub const OSC_PARSE_CAP: usize = 64 << 10;

#[derive(Debug, Default, Clone)]
pub struct Ground {
    st: St,
    /// Continuation bytes still owed by a multi-byte UTF-8 character.
    utf8: u8,
    params: Vec<u8>,
    params_overflow: bool,
    /// Whether the stream so far leaves the terminal on the alternate
    /// screen (last alt-screen switch was an enter).
    alt: bool,
    /// The byte after ESC that opened the current string (`]`, `P`, `X`,
    /// `^`, `_`): what `reopen` replays.
    opener: u8,
    /// DECSTBM scroll margins (1-based top, bottom) when set to anything
    /// but the full screen. The mirror keeps them privately; keyframes
    /// re-assert them from here.
    margins: Option<(u16, u16)>,
    /// Screen height (0 = unknown).
    rows: u16,
    /// Body bytes of the current OSC so far.
    osc_body: usize,
    /// Ranges (into the bytes of the last `feed`) of OSC body bytes past
    /// OSC_PARSE_CAP: never terminators, ESC, CAN or SUB.
    skips: Vec<(usize, usize)>,
}

impl Ground {
    pub fn new() -> Self {
        Self::default()
    }

    /// True between sequences and between characters — the only place a
    /// mark may be inserted or a keyframe taken.
    pub fn at_ground(&self) -> bool {
        self.st == St::Ground && self.utf8 == 0
    }

    /// Advance over `bytes`. Returns the indices (into `bytes`) of the FINAL
    /// byte of every alternate-screen ENTER (`CSI ? 47 h`, `? 1047 h`,
    /// `? 1049 h`, also inside a combined `? 1;1049 h`): the switch takes
    /// effect when that byte is parsed, so everything before the index still
    /// renders onto the primary grid.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<usize> {
        let mut alts = Vec::new();
        self.skips.clear();
        for (i, &b) in bytes.iter().enumerate() {
            // CAN / SUB abort any sequence (vte "anywhere" transitions).
            if (b == 0x18 || b == 0x1a) && self.st != St::Ground {
                self.st = St::Ground;
                continue;
            }
            match self.st {
                St::Ground => self.ground_byte(b),
                St::Esc => self.esc_byte(b),
                St::EscInter => {
                    if b == 0x1b {
                        self.enter_esc();
                    } else if (0x30..=0x7e).contains(&b) {
                        self.st = St::Ground;
                    }
                }
                St::Csi => {
                    if b == 0x1b {
                        self.enter_esc();
                    } else if (0x40..=0x7e).contains(&b) {
                        if (b == b'h' || b == b'l') && self.is_alt_switch() {
                            if b == b'h' {
                                alts.push(i);
                            }
                            self.alt = b == b'h';
                        }
                        if b == b'r' {
                            self.note_margins();
                        }
                        self.st = St::Ground;
                    } else if (0x20..=0x3f).contains(&b) {
                        if self.params.len() < PARAM_CAP {
                            self.params.push(b);
                        } else {
                            self.params_overflow = true;
                        }
                    }
                    // C0 controls inside a CSI execute without leaving it.
                }
                St::Osc => match b {
                    0x07 => self.st = St::Ground,
                    0x1b => self.st = St::StrEsc,
                    _ => {
                        self.osc_body += 1;
                        if self.osc_body > OSC_PARSE_CAP {
                            match self.skips.last_mut() {
                                Some(r) if r.1 == i => r.1 = i + 1,
                                _ => self.skips.push((i, i + 1)),
                            }
                        }
                    }
                },
                St::Str => {
                    if b == 0x1b {
                        self.st = St::StrEsc;
                    }
                }
                St::StrEsc => {
                    if b == b'\\' {
                        self.st = St::Ground;
                    } else {
                        // vte: the ESC ended the string and opened a new
                        // escape sequence; this byte belongs to it.
                        self.st = St::Esc;
                        self.esc_byte(b);
                    }
                }
            }
        }
        alts
    }

    fn enter_esc(&mut self) {
        self.st = St::Esc;
        self.utf8 = 0;
    }

    /// OSC body bytes of the last `feed` a parser is not given (see
    /// `OSC_PARSE_CAP`), as ascending, disjoint ranges.
    pub fn skips(&self) -> &[(usize, usize)] {
        &self.skips
    }

    /// Bytes that put a parser at ground into the state this stream is in
    /// now (inside a string, an escape or a CSI) — so a replay that starts
    /// from a snapshot taken off ground, or a client handed an image while
    /// a long string is still arriving, reads what follows exactly as the
    /// mirror does. Empty at ground (and mid-UTF-8, which no parser state
    /// can express).
    pub fn reopen(&self) -> Vec<u8> {
        match self.st {
            St::Ground => Vec::new(),
            St::Esc | St::EscInter => b"\x1b".to_vec(),
            St::Csi => {
                let mut v = b"\x1b[".to_vec();
                v.extend_from_slice(&self.params);
                v
            }
            St::Osc | St::Str => vec![0x1b, self.opener],
            St::StrEsc => vec![0x1b, self.opener, 0x1b],
        }
    }

    /// The DECSTBM margins in effect, if not the full screen.
    pub fn margins(&self) -> Option<(u16, u16)> {
        self.margins
    }

    /// A resize (and RIS) resets the scroll region to the full screen.
    pub fn reset_margins(&mut self) {
        self.margins = None;
    }

    /// The screen height DECSTBM's default bottom and its validity check
    /// depend on (the engine keeps it current).
    pub fn set_rows(&mut self, rows: u16) {
        self.rows = rows;
    }

    /// DECSTBM, read exactly as the mirror (vte + alacritty) reads it: only
    /// a plain `CSI top ; bottom r` (a private marker or an intermediate —
    /// `CSI … $ r` is DECCARA — makes it another sequence); the first two
    /// parameters count (0 or missing = default); an empty region (`top >=
    /// bottom`, bottom defaulting to the screen height) is ignored, leaving
    /// the margins as they were.
    fn note_margins(&mut self) {
        if self.params_overflow || !self.params.iter().all(|c| c.is_ascii_digit() || *c == b';') {
            return;
        }
        let mut parts = self.params.split(|&c| c == b';');
        let mut num = || {
            parts
                .next()
                .and_then(|p| std::str::from_utf8(p).ok())
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&v| v > 0)
                .map(|v| v.min(u16::MAX as u32) as u16)
        };
        let top = num().unwrap_or(1);
        let bottom = num();
        let rows = if self.rows == 0 { u16::MAX } else { self.rows };
        // As the terminal does: the region is judged on the bottom AS SENT
        // (alacritty clamps it to the screen only after accepting it — a
        // `12;20r` on 12 rows is a one-line region at the last row). The
        // raw values are kept and re-sent as is, so the image's terminal
        // clamps them exactly as the mirror did.
        if top >= bottom.unwrap_or(rows) {
            return;
        }
        self.margins = match bottom {
            None if top == 1 => None,
            Some(b) if top == 1 && b >= rows => None,
            b => Some((top, b.unwrap_or(u16::MAX))),
        };
    }

    fn ground_byte(&mut self, b: u8) {
        if b == 0x1b {
            self.enter_esc();
        } else if self.utf8 > 0 && (b & 0xc0) == 0x80 {
            self.utf8 -= 1;
        } else if (0xf0..0xf8).contains(&b) {
            self.utf8 = 3;
        } else if (0xe0..0xf0).contains(&b) {
            self.utf8 = 2;
        } else if (0xc2..0xe0).contains(&b) {
            self.utf8 = 1;
        } else {
            // ASCII, a stray continuation byte or an invalid lead: the
            // decoder resynchronizes here, so this is a character boundary.
            self.utf8 = 0;
        }
    }

    fn esc_byte(&mut self, b: u8) {
        self.st = match b {
            b'[' => {
                self.params.clear();
                self.params_overflow = false;
                St::Csi
            }
            b']' => {
                self.opener = b;
                self.osc_body = 0;
                St::Osc
            }
            b'P' | b'X' | b'^' | b'_' => {
                self.opener = b;
                St::Str
            }
            0x1b => St::Esc,
            0x20..=0x2f => St::EscInter,
            // Final byte of a two-byte escape (ESC 7, ESC =, ESC M, …) — or a
            // C0 control, which vte executes and stays in escape for; both
            // are rare enough that treating the latter as ground is safe for
            // MARK placement (a mark is an OSC, which also ends the escape).
            b'c' => {
                // RIS: full reset, margins included.
                self.margins = None;
                St::Ground
            }
            0x30..=0x7e => St::Ground,
            _ => St::Esc,
        };
    }

    /// The stream so far leaves the terminal on the alternate screen.
    pub fn in_alt(&self) -> bool {
        self.alt
    }

    fn is_alt_switch(&self) -> bool {
        if self.params_overflow || self.params.first() != Some(&b'?') {
            return false;
        }
        // Numeric, so `?01049h` is the same switch as `?1049h`.
        self.params[1..]
            .split(|&c| c == b';')
            .filter_map(|p| std::str::from_utf8(p).ok()?.parse::<u32>().ok())
            .any(|n| n == 47 || n == 1047 || n == 1049)
    }
}

#[cfg(test)]
mod tests {
    use super::Ground;

    fn at_ground_after(bytes: &[u8]) -> bool {
        let mut g = Ground::new();
        g.feed(bytes);
        g.at_ground()
    }

    #[test]
    fn ground_tracks_sequences_and_utf8() {
        assert!(at_ground_after(b"plain text\r\n"));
        assert!(!at_ground_after(b"\x1b"));
        assert!(!at_ground_after(b"\x1b[3"));
        assert!(at_ground_after(b"\x1b[31m"));
        assert!(!at_ground_after(b"\x1b]0;title"));
        assert!(at_ground_after(b"\x1b]0;title\x07"));
        assert!(at_ground_after(b"\x1b]0;title\x1b\\"));
        assert!(!at_ground_after(b"\x1bPq#0;2;0;0;0\x07")); // BEL does not end DCS
        assert!(at_ground_after(b"\x1bPq#0\x1b\\"));
        assert!(!at_ground_after("日".as_bytes().split_at(2).0));
        assert!(at_ground_after("日本 ✓".as_bytes()));
        assert!(at_ground_after(b"\x1b(B"));
        assert!(!at_ground_after(b"\x1b("));
        // CAN aborts.
        assert!(at_ground_after(b"\x1b[12\x18"));
        // ESC inside an OSC opens a new sequence.
        assert!(!at_ground_after(b"\x1b]0;t\x1b["));
        assert!(at_ground_after(b"\x1b]0;t\x1b[m"));
    }

    #[test]
    fn chunk_splits_do_not_change_the_verdict() {
        let stream = "a\x1b[1;31mb\x1b]7717;tok;pre;7b7d\x07日本\x1b[?1049h\x1b[2J".as_bytes();
        for cut in 0..stream.len() {
            let mut g = Ground::new();
            let mut alts = g.feed(&stream[..cut]);
            alts.extend(g.feed(&stream[cut..]).into_iter().map(|i| i + cut));
            let mut whole = Ground::new();
            let walts = whole.feed(stream);
            assert_eq!(alts, walts, "cut {cut}");
            assert_eq!(g.at_ground(), whole.at_ground());
        }
    }

    /// Round 2 (Opus-B N2): a long legitimate string (an inline image, an
    /// OSC 52 copy) stays ONE string however long it is — the stream is off
    /// ground until its terminator, so nothing is ever spliced into it.
    #[test]
    fn long_strings_stay_strings_until_terminated() {
        for (opener, end) in [(&b"\x1b]1337;File=x:"[..], &b"\x07"[..]), (b"\x1bPq", b"\x1b\\"), (b"\x1b_G", b"\x1b\\")] {
            let mut g = Ground::new();
            g.feed(opener);
            for _ in 0..64 {
                g.feed(&[b'A'; 16 << 10]);
                assert!(!g.at_ground(), "{opener:?} must stay a string");
            }
            g.feed(end);
            assert!(g.at_ground(), "{opener:?} ends at its terminator");
        }
    }

    /// Parsers are spared an OSC body past OSC_PARSE_CAP (vte would buffer
    /// it whole) — but never its terminator, an ESC, CAN or SUB.
    #[test]
    fn osc_bodies_past_the_parse_cap_are_skipped() {
        let cap = super::OSC_PARSE_CAP;
        let mut g = Ground::new();
        g.feed(b"\x1b]0;");
        assert!(g.skips().is_empty());
        g.feed(&vec![b'a'; cap + 100]);
        assert_eq!(g.skips(), &[(cap - 2, cap + 100)], "past the cap (2 body bytes came first)");
        g.feed(b"bb\x07after");
        assert_eq!(g.skips(), &[(0, 2)], "the BEL itself is never skipped");
        assert!(g.at_ground());
        g.feed(b"\x1b]0;short\x07");
        assert!(g.skips().is_empty(), "a new string starts counting again");
    }

    /// `reopen` puts a fresh parser into the same string/sequence state, so
    /// a replay from an off-ground snapshot reads the rest as the mirror does.
    #[test]
    fn reopen_restores_the_parser_state() {
        for (head, rest) in [
            (&b"\x1b]0;tit"[..], &b"le\x07after"[..]),
            (b"\x1bPqdata", b"more\x1b\\after"),
            (b"\x1b[3", b"8;5;1mafter"),
            (b"\x1b]0;t\x1b", b"\\after"),
        ] {
            let mut g = Ground::new();
            g.feed(head);
            let mut fresh = Ground::new();
            fresh.feed(&g.reopen());
            fresh.feed(rest);
            let mut whole = Ground::new();
            whole.feed(head);
            whole.feed(rest);
            assert_eq!(fresh.at_ground(), whole.at_ground(), "{head:?}");
            assert!(fresh.at_ground());
        }
        assert!(Ground::new().reopen().is_empty());
    }

    /// Round 2 (Neon-1 N2): DECSTBM is tracked exactly as the mirror applies
    /// it — an empty region, a private or intermediate form (DECCARA) or a
    /// three-parameter one leaves the margins as they were.
    #[test]
    fn margins_and_numeric_alt_params() {
        let mut g = Ground::new();
        g.feed(b"\x1b[2;20r");
        assert_eq!(g.margins(), Some((2, 20)));
        g.set_rows(24);
        for ignored in [&b"\x1b[20;5r"[..], b"\x1b[7;7r", b"\x1b[1;1;24;80;0$r", b"\x1b[3;6$r", b"\x1b[?1r", b"\x1b[>4r", b"\x1b[30r"] {
            g.feed(ignored);
            assert_eq!(g.margins(), Some((2, 20)), "{ignored:?} must not change the margins");
        }
        g.feed(b"\x1b[3;9;5r");
        assert_eq!(g.margins(), Some((3, 9)), "the first two parameters count");
        g.feed(b"\x1b[1;24r");
        assert_eq!(g.margins(), None, "the full screen");
        g.feed(b"\x1b[r");
        assert_eq!(g.margins(), None);
        g.feed(b"\x1b[3;10r\x1bc");
        assert_eq!(g.margins(), None, "RIS resets");
        let alts = g.feed(b"\x1b[?01049h");
        assert_eq!(alts.len(), 1, "leading zeros are the same mode");
    }

    #[test]
    fn alt_enter_positions() {
        let mut g = Ground::new();
        let s = b"x\x1b[?1049hy\x1b[?25l\x1b[?1;47h\x1b[?1049l\x1b[?10490h";
        let alts = g.feed(s);
        assert_eq!(alts.len(), 2);
        assert_eq!(s[alts[0]], b'h');
        assert_eq!(&s[alts[0] - 5..=alts[0]], b"?1049h");
        assert_eq!(&s[alts[1] - 5..=alts[1]], b"?1;47h");
        // ?1049l came after the second enter: back on the primary screen.
        assert!(!g.in_alt());
        g.feed(b"\x1b[?1049h");
        assert!(g.in_alt());
    }
}
