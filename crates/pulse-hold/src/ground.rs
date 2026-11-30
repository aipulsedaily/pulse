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
                    _ => {}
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
            b']' => St::Osc,
            b'P' | b'X' | b'^' | b'_' => St::Str,
            0x1b => St::Esc,
            0x20..=0x2f => St::EscInter,
            // Final byte of a two-byte escape (ESC 7, ESC =, ESC M, …) — or a
            // C0 control, which vte executes and stays in escape for; both
            // are rare enough that treating the latter as ground is safe for
            // MARK placement (a mark is an OSC, which also ends the escape).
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
        self.params[1..]
            .split(|&c| c == b';')
            .any(|p| p == b"47" || p == b"1047" || p == b"1049")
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
