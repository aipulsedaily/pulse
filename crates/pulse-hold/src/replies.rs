//! Matching terminal REPLIES to the queries they answer.
//!
//! While a client is attached, its terminal answers the application's VT
//! queries (DSR/CPR, DA, XTWINOPS, OSC colours, DECRQM…); the holder only
//! remembers what its mirror WOULD answer, so it can answer itself — exactly
//! once — if the client leaves first. A query is settled only by the reply
//! that answers IT: an arrow key, Esc, a win32-input-mode key or a bracketed
//! paste settles nothing, and with several queries out each reply retires
//! only its own. Replies may arrive split across any number of input
//! frames.

/// What identifies a reply: its CSI shape (private marker, intermediates,
/// final byte, and the selector parameter where the final byte alone is
/// ambiguous), or its OSC selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyKey {
    Csi { marker: u8, inter: Vec<u8>, fin: u8, sel: Option<u32> },
    Osc(String),
}

const SEQ_MAX: usize = 512;

fn csi_key(body: &[u8], fin: u8) -> ReplyKey {
    let marker = match body.first() {
        Some(&m) if b"<=>?".contains(&m) => m,
        _ => 0,
    };
    let params_end = body.iter().position(|b| (0x20..=0x2f).contains(b)).unwrap_or(body.len());
    let inter = body[params_end..].to_vec();
    let params = &body[usize::from(marker != 0)..params_end];
    let first = params
        .split(|&c| c == b';' || c == b':')
        .next()
        .and_then(|p| std::str::from_utf8(p).ok())
        .and_then(|s| s.parse::<u32>().ok());
    // Where the final byte alone names several different replies, the
    // first parameter tells them apart (XTWINOPS 4/8/…; DECRPM's mode).
    let sel = match (fin, inter.as_slice()) {
        (b't', _) | (b'y', b"$") => first,
        _ => None,
    };
    ReplyKey::Csi { marker, inter, fin, sel }
}

fn osc_key(body: &[u8]) -> ReplyKey {
    let s = String::from_utf8_lossy(body);
    let mut it = s.splitn(3, ';');
    let a = it.next().unwrap_or("");
    let key = if a == "4" { format!("4;{}", it.next().unwrap_or("")) } else { a.to_string() };
    ReplyKey::Osc(key)
}

impl ReplyKey {
    /// R15 (A1; integration): is this reply one the ATTACHED terminal is
    /// known to give? REQUIRED is exactly that set — measured, not assumed:
    /// Pulse's terminal behind ConPTY and ssh.exe (the console host answers
    /// some itself, Pulse's daemon the ones it passes on) answered, on the
    /// R15 integration run (`vtq.py` over the loopback rig):
    ///   DA1 `CSI ? … c`, DA2 `CSI > … c`, DSR `CSI 0 n`, CPR `CSI … R`,
    ///   DECRQM (`CSI ? Ps ; Pm $ y` and `CSI Ps ; Pm $ y`), XTWINOPS 14t
    ///   (`CSI 4 ; … t`) and 18t (`CSI 8 ; … t`) — plus DA3 and DECRQSS,
    ///   which the mirror never answers (DCS replies: no key here);
    /// and left UNANSWERED: OSC 4/10/11/12 (colours), XTWINOPS 13t/19t, the
    /// kitty keyboard query and XTVERSION. Only a required query may hold
    /// a client to the reply (vim asks DA2 and DECRQM at every start: they
    /// are answered, so an idle vim keeps its client); EVERYTHING ELSE is
    /// optional — retired unanswered once its wait is over, never a reason
    /// to hand a client off — including any reply a future mirror adds that
    /// is not in this list.
    pub fn required(&self) -> bool {
        match self {
            ReplyKey::Csi { marker, inter, fin, sel } => match (*marker, inter.as_slice(), *fin) {
                (b'?' | b'>', b"", b'c') => true,      // DA1, DA2
                (0, b"", b'n' | b'R') => true,         // DSR, CPR
                (0 | b'?', b"$", b'y') => true,        // DECRPM (DECRQM's reply)
                (0, b"", b't') => matches!(sel, Some(4 | 8)), // XTWINOPS 14t, 18t
                _ => false,
            },
            ReplyKey::Osc(_) => false,
        }
    }

    /// Not `required`: a query the attached terminal may simply not answer.
    pub fn optional(&self) -> bool {
        !self.required()
    }
}

/// The key of one complete reply (as the mirror produced it).
pub fn key_of(reply: &[u8]) -> Option<ReplyKey> {
    let mut s = ReplyScan::default();
    let mut k = None;
    s.feed(reply, |x| k = Some(x));
    k
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum St {
    #[default]
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

/// Streaming scanner over a client's input: reports the key of every
/// complete CSI/OSC sequence it carries, across frame boundaries, and
/// nothing while a bracketed paste is open (pasted text is not a reply).
#[derive(Debug, Default, Clone)]
pub struct ReplyScan {
    st: St,
    buf: Vec<u8>,
    paste: bool,
}

impl ReplyScan {
    pub fn feed(&mut self, bytes: &[u8], mut found: impl FnMut(ReplyKey)) {
        for &b in bytes {
            match self.st {
                St::Ground => {
                    if b == 0x1b {
                        self.st = St::Esc;
                    }
                }
                St::Esc => {
                    self.buf.clear();
                    self.st = match b {
                        b'[' => St::Csi,
                        b']' => St::Osc,
                        0x1b => St::Esc,
                        // Alt+key, SS3 keys (ESC O A): not a reply.
                        _ => St::Ground,
                    };
                }
                St::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        let key = csi_key(&self.buf, b);
                        self.st = St::Ground;
                        if let ReplyKey::Csi { marker: 0, fin: b'~', .. } = &key {
                            let n = std::str::from_utf8(&self.buf).ok().and_then(|s| s.parse::<u32>().ok());
                            match n {
                                Some(200) => self.paste = true,
                                Some(201) => self.paste = false,
                                _ => {}
                            }
                            continue;
                        }
                        if !self.paste {
                            found(key);
                        }
                    } else if b == 0x1b {
                        self.st = St::Esc;
                    } else if (0x20..=0x3f).contains(&b) && self.buf.len() < SEQ_MAX {
                        self.buf.push(b);
                    } else if b == 0x18 || b == 0x1a || self.buf.len() >= SEQ_MAX {
                        self.st = St::Ground;
                    }
                }
                St::Osc => match b {
                    0x07 => {
                        self.st = St::Ground;
                        if !self.paste {
                            found(osc_key(&self.buf));
                        }
                    }
                    0x1b => self.st = St::OscEsc,
                    0x18 | 0x1a => self.st = St::Ground,
                    _ => {
                        if self.buf.len() < SEQ_MAX {
                            self.buf.push(b);
                        }
                    }
                },
                St::OscEsc => {
                    if b == b'\\' {
                        self.st = St::Ground;
                        if !self.paste {
                            found(osc_key(&self.buf));
                        }
                    } else {
                        // The ESC ended the string and opened something new
                        // (this byte is its first, as in St::Esc).
                        self.buf.clear();
                        self.st = match b {
                            b'[' => St::Csi,
                            b']' => St::Osc,
                            0x1b => St::Esc,
                            _ => St::Ground,
                        };
                    }
                }
            }
        }
    }
}

/// Outstanding queries, oldest first: each with the key of the reply that
/// settles it and the answer the holder gives if no client does.
#[derive(Debug)]
pub struct Pending<T> {
    items: std::collections::VecDeque<(T, Option<ReplyKey>, Vec<u8>)>,
}

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self { items: std::collections::VecDeque::new() }
    }
}

impl<T> Pending<T> {
    pub fn push(&mut self, tag: T, reply: Vec<u8>) {
        let key = key_of(&reply);
        self.items.push_back((tag, key, reply));
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn oldest(&self) -> Option<&T> {
        self.items.front().map(|x| &x.0)
    }

    /// A reply arrived: retire the OLDEST query it answers (only that one).
    pub fn settle(&mut self, key: &ReplyKey) -> bool {
        if let Some(i) = self.items.iter().position(|x| x.1.as_ref() == Some(key)) {
            self.items.remove(i);
            return true;
        }
        false
    }

    /// R15 (A1; integration): the oldest REQUIRED query (see
    /// `ReplyKey::required`). A reply without a key (a DCS, say) is
    /// optional: no client reply could ever settle it, and nothing shows
    /// the attached terminal gives it.
    pub fn oldest_required(&self) -> Option<&T> {
        self.items.iter().find(|x| x.1.as_ref().is_some_and(ReplyKey::required)).map(|x| &x.0)
    }

    /// R15 (A1): forget (unanswered) the OPTIONAL queries for which
    /// `expired(tag)` holds — "declined", as by any terminal without the
    /// feature; how many were retired. A required query is never retired
    /// here: it stays until its own reply or the holder's handoff answers it.
    pub fn retire_optional(&mut self, expired: impl Fn(&T) -> bool) -> usize {
        let before = self.items.len();
        self.items.retain(|x| x.1.as_ref().is_some_and(ReplyKey::required) || !expired(&x.0));
        before - self.items.len()
    }

    /// Every unsettled answer, in order, and forget them.
    pub fn drain_answers(&mut self) -> (usize, Vec<u8>) {
        let n = self.items.len();
        let v = self.items.drain(..).flat_map(|x| x.2).collect();
        (n, v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(chunks: &[&[u8]]) -> Vec<ReplyKey> {
        let mut s = ReplyScan::default();
        let mut v = Vec::new();
        for c in chunks {
            s.feed(c, |k| v.push(k));
        }
        v
    }

    #[test]
    fn replies_match_only_their_own_query() {
        let cpr = key_of(b"\x1b[12;40R").unwrap();
        let da1 = key_of(b"\x1b[?6c").unwrap();
        let da2 = key_of(b"\x1b[>0;95;0c").unwrap();
        let osc11 = key_of(b"\x1b]11;rgb:0000/0000/0000\x1b\\").unwrap();
        let size = key_of(b"\x1b[8;24;80t").unwrap();
        assert_ne!(cpr, da1);
        assert_ne!(da1, da2);
        assert_eq!(key_of(b"\x1b[3;7R"), Some(cpr.clone()));
        assert_eq!(key_of(b"\x1b[?62;22c"), Some(da1.clone()));
        assert_eq!(key_of(b"\x1b]11;rgb:ffff/ffff/ffff\x07"), Some(osc11.clone()));
        assert_ne!(key_of(b"\x1b[4;480;640t"), Some(size));
        assert_ne!(key_of(b"\x1b]10;rgb:1/2/3\x07"), Some(osc11));
    }

    /// R15 (A1; integration): REQUIRED is exactly what the attached terminal
    /// answers. Each pair is (the mirror's reply — what the holder owes —,
    /// the attached terminal's own reply, recorded through Pulse behind
    /// ConPTY and ssh.exe on the R15 integration run): the terminal's
    /// reply settles the mirror's query, and it is required. The queries the
    /// attached terminal left unanswered are optional, and so is a reply
    /// the scanner cannot key (a DCS).
    #[test]
    fn required_queries_are_exactly_those_the_attached_terminal_answers() {
        let answered: [(&str, &[u8], &[u8]); 9] = [
            ("DA1", b"\x1b[?6c", b"\x1b[?61;6;7;21;22;23;24;28;32;42c"),
            ("DA2", b"\x1b[>0;2600;1c", b"\x1b[>0;10;1c"),
            ("DSR", b"\x1b[0n", b"\x1b[0n"),
            ("CPR", b"\x1b[12;40R", b"\x1b[1;1R"),
            ("DECRQM private", b"\x1b[?2004;1$y", b"\x1b[?2004;2$y"),
            ("DECRQM private 1", b"\x1b[?1;2$y", b"\x1b[?1;2$y"),
            ("DECRQM ansi", b"\x1b[4;2$y", b"\x1b[4;2$y"),
            ("XTWINOPS 14t", b"\x1b[4;384;640t", b"\x1b[4;672;1280t"),
            ("XTWINOPS 18t", b"\x1b[8;24;80t", b"\x1b[8;42;160t"),
        ];
        for (name, mirror, terminal) in answered {
            let k = key_of(mirror).unwrap_or_else(|| panic!("{name}: keyed"));
            assert!(k.required() && !k.optional(), "{name}: answered by the attached terminal: required");
            assert_eq!(key_of(terminal).as_ref(), Some(&k), "{name}: the terminal's own reply settles it");
        }
        let unanswered: [(&str, &[u8]); 8] = [
            ("OSC 10", b"\x1b]10;rgb:0/0/0\x07"),
            ("OSC 11", b"\x1b]11;rgb:0/0/0\x1b\\"),
            ("OSC 12", b"\x1b]12;rgb:0/0/0\x07"),
            ("OSC 4", b"\x1b]4;1;rgb:0/0/0\x07"),
            ("XTWINOPS 19t", b"\x1b[9;50;200t"),
            ("XTWINOPS 13t", b"\x1b[3;0;0t"),
            ("kitty keyboard", b"\x1b[?0u"),
            ("OSC 52", b"\x1b]52;c;x\x07"),
        ];
        for (name, mirror) in unanswered {
            let k = key_of(mirror).unwrap_or_else(|| panic!("{name}: keyed"));
            assert!(k.optional() && !k.required(), "{name}: not answered by the attached terminal: optional");
        }
        assert_eq!(key_of(b"\x1bP>|xterm(1)\x1b\\"), None, "premise: a DCS reply (XTVERSION) has no key");
        let mut p: Pending<u8> = Pending::default();
        p.push(1, b"\x1bP>|xterm(1)\x1b\\".to_vec());
        p.push(2, b"\x1b[9;50;200t".to_vec());
        p.push(3, b"\x1b[>0;2600;1c".to_vec());
        assert_eq!(p.oldest_required(), Some(&3), "an unkeyed or unanswered query never holds the client");
        assert_eq!(p.retire_optional(|_| true), 2, "both retired once expired");
        assert_eq!(p.drain_answers(), (1, b"\x1b[>0;2600;1c".to_vec()), "the DA2 still owed");
    }

    /// R15 (A1): the colour queries are optional, a CPR is not.
    #[test]
    fn only_colour_queries_are_optional() {
        for r in [&b"\x1b]11;rgb:0/0/0\x07"[..], b"\x1b]10;rgb:0/0/0\x07", b"\x1b]12;rgb:0/0/0\x07", b"\x1b]4;1;rgb:0/0/0\x07"] {
            assert!(key_of(r).unwrap().optional(), "{r:?}");
        }
        for r in [&b"\x1b[3;7R"[..], b"\x1b[0n", b"\x1b[?62;22c", b"\x1b[>0;95;0c", b"\x1b[8;24;80t", b"\x1b[?2004;1$y"] {
            assert!(!key_of(r).unwrap().optional(), "{r:?}");
        }
        let mut p: Pending<u8> = Pending::default();
        p.push(1, b"\x1b]11;rgb:0/0/0\x07".to_vec());
        p.push(2, b"\x1b[1;1R".to_vec());
        p.push(3, b"\x1b]10;rgb:0/0/0\x07".to_vec());
        assert_eq!(p.oldest_required(), Some(&2));
        assert_eq!(p.retire_optional(|t| *t < 3), 1, "only the expired optional one");
        assert_eq!(p.drain_answers(), (2, b"\x1b[1;1R\x1b]10;rgb:0/0/0\x07".to_vec()));
    }

    #[test]
    fn keys_and_pastes_settle_nothing() {
        let cpr = key_of(b"\x1b[5;7R").unwrap();
        let da1 = key_of(b"\x1b[?6c").unwrap();
        let input: &[&[u8]] = &[
            b"\x1b[A\x1b[1;5D\x1b",          // arrows, then a bare Esc…
            b"a\x1bOP",                      // …Alt+a, SS3 F1
            b"\x1b[65;30;97;1;0;1_",         // a win32-input-mode key
            b"\x1b[200~paste \x1b[5;7R x\x1b[201~", // a pasted reply-lookalike
        ];
        let got = keys(input);
        assert!(!got.contains(&cpr) && !got.contains(&da1), "{got:?}");
    }

    #[test]
    fn fragmented_replies_are_assembled() {
        let da1 = key_of(b"\x1b[?6c").unwrap();
        let osc = key_of(b"\x1b]11;rgb:0/0/0\x07").unwrap();
        assert_eq!(keys(&[b"\x1b", b"[?6", b"2;2", b"2c"]), vec![da1]);
        assert_eq!(keys(&[b"x\x1b]11;rg", b"b:0/0/0\x1b", b"\\y"]), vec![osc]);
    }

    #[test]
    fn pending_retires_exactly_the_answered_query() {
        let mut p: Pending<u8> = Pending::default();
        p.push(1, b"\x1b[1;1R".to_vec());
        p.push(2, b"\x1b[?6c".to_vec());
        let mut s = ReplyScan::default();
        // An arrow key, then the DA answer in two pieces.
        for c in [&b"\x1b[A"[..], b"\x1b[?6", b"2;22c"] {
            s.feed(c, |k| {
                p.settle(&k);
            });
        }
        assert_eq!(p.len(), 1, "only the DA query is settled");
        assert_eq!(p.drain_answers(), (1, b"\x1b[1;1R".to_vec()), "the CPR is still owed, once");
        assert!(p.is_empty());
    }
}
