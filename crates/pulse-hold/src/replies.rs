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
    /// R15 (A1, Neon 1 F1 / Astra 10 / Opus A L1): a query a terminal may
    /// simply NOT answer — the colour queries (OSC 4 palette, OSC 10/11/12
    /// foreground/background/cursor), which the Windows console swallows
    /// and every program asks with a timeout of its own. Everything else
    /// (CPR/DSR, DA, XTWINOPS, DECRQM, …) is REQUIRED: the attached
    /// terminal always answers it, and a program may block on it.
    pub fn optional(&self) -> bool {
        match self {
            ReplyKey::Osc(k) => k.starts_with("4;") || matches!(k.as_str(), "10" | "11" | "12"),
            ReplyKey::Csi { .. } => false,
        }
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

    /// R15 (A1): the oldest REQUIRED query (see `ReplyKey::optional`; a
    /// reply without a key is required too — nothing proves it optional).
    pub fn oldest_required(&self) -> Option<&T> {
        self.items.iter().find(|x| !x.1.as_ref().is_some_and(ReplyKey::optional)).map(|x| &x.0)
    }

    /// R15 (A1): forget (unanswered) the OPTIONAL queries for which
    /// `expired(tag)` holds — "declined", as by any terminal without the
    /// feature; how many were retired. A required query is never retired
    /// here: it stays until its own reply or the holder's handoff answers it.
    pub fn retire_optional(&mut self, expired: impl Fn(&T) -> bool) -> usize {
        let before = self.items.len();
        self.items.retain(|x| !(x.1.as_ref().is_some_and(ReplyKey::optional) && expired(&x.0)));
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

    /// R15 (A1): only the colour queries are optional.
    #[test]
    fn only_colour_queries_are_optional() {
        for r in [&b"\x1b]11;rgb:0/0/0\x07"[..], b"\x1b]10;rgb:0/0/0\x07", b"\x1b]12;rgb:0/0/0\x07", b"\x1b]4;1;rgb:0/0/0\x07"] {
            assert!(key_of(r).unwrap().optional(), "{r:?}");
        }
        for r in [&b"\x1b[3;7R"[..], b"\x1b[0n", b"\x1b[?62;22c", b"\x1b[>0;95;0c", b"\x1b[8;24;80t", b"\x1b[?2004;1$y", b"\x1b]52;c;x\x07"] {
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
