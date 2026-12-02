//! Holder ⇄ attach-client framing over the per-session unix socket: Pulse's
//! own framing (u32 LE length + bincode), proven in the prototype.
//!
//! Both ends are always the SAME binary: an attach client that finds a
//! holder of another generation re-execs that holder's own executable
//! (`/proc/<pid>/exe`) before speaking, so this enum never needs cross-version
//! compatibility. (The pulse.exe-facing pipe framing, which does, is
//! `pipe` below.)

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

/// Largest frame either side accepts (Pulse's `MAX_FRAME`).
pub const MAX_FRAME: u32 = 32 << 20;

/// A `--since` reference: a mark id within one holder instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Since {
    pub inst: String,
    pub mark: u64,
}

impl Since {
    /// `<inst>:<mark>` — the argv form.
    pub fn parse(s: &str) -> Option<Self> {
        let (inst, mark) = s.split_once(':')?;
        if inst.is_empty() || !inst.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Since {
            inst: inst.to_string(),
            mark: mark.parse().ok()?,
        })
    }

    pub fn render(&self) -> String {
        format!("{}:{}", self.inst, self.mark)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachReq {
    pub proto: u32,
    pub cols: u16,
    pub rows: u16,
    pub since: Option<Since>,
    /// The per-connection holder token the in-band verbs are stamped with.
    pub htok: String,
    /// The per-session secret (32 bytes). The first attach of a fresh
    /// holder sets it; every later attach must present it.
    pub secret: Vec<u8>,
    /// The connecting sshd session's `SSH_AUTH_SOCK`, if any: the holder
    /// re-points its stable agent symlink at it (agent forwarding survives
    /// reattach, the usual tmux fix).
    pub agent_sock: Option<String>,
    /// Who is connecting (the sshd session's `SSH_CONNECTION` peer), shown
    /// to the client this attach kicks.
    pub peer: String,
    /// Phase 5 pipe lane: the client speaks `pipe` frames to pulse.exe
    /// instead of raw VT to a tty.
    pub pipe: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum C2H {
    /// TEST ONLY (`test-proto-next`): a genuinely different wire — every
    /// variant index shifts, as a real protocol change would.
    #[cfg(feature = "test-proto-next")]
    NextOnly,
    Attach(AttachReq),
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    /// Session metadata as one JSON line (no secret needed: no content).
    Ls,
    /// The mirror's visible screen as text (debug/harness; needs the secret).
    Screen { secret: Vec<u8> },
    /// End the session: the holder closes the PTY master, which hangs up
    /// every process on it (root-owned ones included). R14 (A5): `expect` —
    /// only while it runs THAT instance (`engine.inst()`); a mismatch is
    /// refused (`Refused("inst <running>")`) and nothing ends. The reply
    /// names the instance ended (`Reply("ok <inst>")`).
    Kill { expect: Option<String> },
    /// The client is leaving on purpose (the session keeps running).
    Detach,
    /// Live-upgrade handoff request (Phase 5): pass the master fd to the
    /// sender over SCM_RIGHTS.
    Handoff { secret: Vec<u8> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum H2C {
    /// TEST ONLY (`test-proto-next`): a genuinely different wire — every
    /// variant index shifts, as a real protocol change would.
    #[cfg(feature = "test-proto-next")]
    NextOnly,
    Output(Vec<u8>),
    Exit(i32),
    Reply(String),
    Refused(String),
    /// Another client took the session over.
    Kicked(String),
}

pub fn io_err<E: std::fmt::Display>(e: E) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// Largest payload a sender puts in ONE frame of a large write (attach
/// images, pastes): far under `MAX_FRAME`, small enough that a queue cap
/// counts whole frames.
pub const CHUNK: usize = 256 << 10;

pub fn encode<T: Serialize>(m: &T) -> std::io::Result<Vec<u8>> {
    let body = bincode::serialize(m).map_err(io_err)?;
    // Never emit what the other side must refuse: the length prefix is a
    // u32 and the reader rejects anything over MAX_FRAME.
    if body.len() > MAX_FRAME as usize {
        return Err(io_err("frame too large"));
    }
    let mut buf = Vec::with_capacity(body.len() + 4);
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    Ok(buf)
}

pub fn write_frame<T: Serialize>(w: &mut impl Write, m: &T) -> std::io::Result<()> {
    w.write_all(&encode(m)?)?;
    w.flush()
}

pub fn read_frame<T: DeserializeOwned>(r: &mut impl Read) -> std::io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len);
    if n > MAX_FRAME {
        return Err(io_err("frame too large"));
    }
    // Grow with the bytes that actually arrive: a 4-byte header alone must
    // not commit 32 MiB.
    let mut buf = Vec::with_capacity((n as usize).min(64 << 10));
    r.take(n as u64).read_to_end(&mut buf)?;
    if buf.len() != n as usize {
        return Err(io_err("short frame"));
    }
    bincode::deserialize(&buf).map_err(io_err)
}

/// Incremental decoder for a non-blocking stream: feed bytes, pop frames.
#[derive(Default)]
pub struct FrameBuf {
    buf: Vec<u8>,
}

impl FrameBuf {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes buffered and not yet popped.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The next complete frame, `Ok(None)` when more bytes are needed, Err
    /// on an oversized or undecodable frame (the peer is then dropped).
    pub fn pop<T: DeserializeOwned>(&mut self) -> std::io::Result<Option<T>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
        if n > MAX_FRAME {
            return Err(io_err("frame too large"));
        }
        let end = 4 + n as usize;
        if self.buf.len() < end {
            return Ok(None);
        }
        let m = bincode::deserialize(&self.buf[4..end]).map_err(io_err)?;
        self.buf.drain(..end);
        Ok(Some(m))
    }
}

/// Phase 5: the framed pipe lane between pulse.exe and the attach client,
/// carried over `ssh -T` stdio (no tty, no ConPTY). Unlike the socket wire,
/// the two ends here are DIFFERENT builds (a Pulse update never upgrades a
/// live holder), so the framing is self-describing and N-1 compatible:
///
/// `[magic 'P'][version][kind][reserved 0][u32 LE len][payload]`
///
/// Unknown kinds are skipped by length; payloads of control kinds are JSON
/// with append-only fields.
pub mod pipe {
    pub const MAGIC: u8 = b'P';
    pub const VERSION: u8 = 1;
    /// pulse.exe → client: JSON hello (`PipeHello`).
    pub const HELLO: u8 = 1;
    /// pulse.exe → client: raw input bytes for the PTY.
    pub const INPUT: u8 = 2;
    /// pulse.exe → client: JSON `{"cols":..,"rows":..}`.
    pub const RESIZE: u8 = 3;
    /// client → pulse.exe: raw output bytes (verbs included, in-band).
    pub const OUTPUT: u8 = 4;
    /// client → pulse.exe: JSON `{"code":..}` — the session ended.
    pub const EXIT: u8 = 5;
    /// either way: liveness (payload echoed back by the other side).
    pub const PING: u8 = 6;
    pub const PONG: u8 = 7;
    /// client → pulse.exe: JSON `{"reason":..}` — the pipe lane cannot be
    /// used (pulse.exe falls back to the ConPTY lane).
    pub const REFUSED: u8 = 8;
    /// client → pulse.exe, first: the attach client itself is reading stdin
    /// (pulse.exe sends HELLO, which carries the secret, only after this —
    /// never blind into whatever else might be reading).
    pub const READY: u8 = 9;
    /// client → pulse.exe: JSON `{"by":..}` — another client took the
    /// session over; do not reconnect.
    pub const KICKED: u8 = 10;
    pub const HEADER: usize = 8;
    /// Largest HELLO a client accepts.
    pub const HELLO_MAX: usize = 16 << 10;
    /// Largest PING payload echoed back.
    pub const PING_MAX: usize = 256;

    /// The HELLO payload: what the tty lane gets through `hauth` and the
    /// tty's size, here in the first frame (stdin of `ssh -T`: never on a
    /// disk or in an argv).
    #[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
    #[serde(default)]
    pub struct PipeHello {
        /// The per-session secret, hex.
        pub secret: String,
        pub cols: u16,
        pub rows: u16,
        /// `TERM` for a session this attach creates (no pty request on
        /// `ssh -T`, so sshd sets none).
        pub term: String,
        /// The per-connection holder token the in-band verbs are stamped
        /// with (never on the remote argv).
        pub htok: String,
    }

    /// One frame. Callers keep payloads at or under `super::CHUNK` (use
    /// [`frames`] for anything larger).
    pub fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
        debug_assert!(payload.len() <= super::MAX_FRAME as usize);
        let mut v = Vec::with_capacity(HEADER + payload.len());
        v.extend_from_slice(&[MAGIC, VERSION, kind, 0]);
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    /// A payload of any size as consecutive frames of at most `CHUNK` bytes
    /// (only for kinds whose payloads concatenate: INPUT, OUTPUT).
    pub fn frames(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(payload.len() + HEADER);
        for c in payload.chunks(super::CHUNK) {
            v.extend(frame(kind, c));
        }
        v
    }

    /// Incremental pipe-frame decoder. `Err` = the stream is not pipe
    /// framing at all (a login banner, a shell error) — the caller abandons
    /// the pipe lane and falls back.
    #[derive(Default)]
    pub struct Decoder {
        buf: Vec<u8>,
    }

    impl Decoder {
        pub fn push(&mut self, bytes: &[u8]) {
            self.buf.extend_from_slice(bytes);
        }

        /// Bytes buffered and not yet popped.
        pub fn len(&self) -> usize {
            self.buf.len()
        }

        pub fn is_empty(&self) -> bool {
            self.buf.is_empty()
        }

        pub fn pop(&mut self) -> Result<Option<(u8, Vec<u8>)>, String> {
            // Fail as soon as the header's fixed bytes disagree: a banner or
            // an error line ("Permission denied", "PULSE-NO-PIPE") is never
            // mistaken for a frame, however long it is.
            if let Some(&b) = self.buf.first() {
                if b != MAGIC {
                    return Err(format!("not a pipe frame (first byte {b:#04x})"));
                }
            }
            if let Some(&v) = self.buf.get(1) {
                if v != VERSION {
                    return Err(format!("unsupported pipe frame version {v:#04x}"));
                }
            }
            if let Some(&r) = self.buf.get(3) {
                if r != 0 {
                    return Err(format!("not a pipe frame (reserved byte {r:#04x})"));
                }
            }
            if self.buf.len() < HEADER {
                return Ok(None);
            }
            let n = u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
            if n > super::MAX_FRAME {
                return Err("pipe frame too large".into());
            }
            let end = HEADER + n as usize;
            if self.buf.len() < end {
                return Ok(None);
            }
            let kind = self.buf[2];
            let payload = self.buf[HEADER..end].to_vec();
            self.buf.drain(..end);
            Ok(Some((kind, payload)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_incrementally() {
        let msgs = vec![
            C2H::Input(b"hello\r".to_vec()),
            C2H::Resize { cols: 100, rows: 30 },
            C2H::Ls,
        ];
        let mut wire = Vec::new();
        for m in &msgs {
            wire.extend(encode(m).unwrap());
        }
        let mut fb = FrameBuf::default();
        let mut got = Vec::new();
        for b in wire.chunks(3) {
            fb.push(b);
            while let Some(m) = fb.pop::<C2H>().unwrap() {
                got.push(format!("{m:?}"));
            }
        }
        assert_eq!(got, msgs.iter().map(|m| format!("{m:?}")).collect::<Vec<_>>());
    }

    #[test]
    fn since_parses_only_well_formed_refs() {
        assert_eq!(
            Since::parse("ab12:7"),
            Some(Since { inst: "ab12".into(), mark: 7 })
        );
        assert_eq!(Since::parse("ab12:x"), None);
        assert_eq!(Since::parse(":7"), None);
        assert_eq!(Since::parse("zz:7"), None);
        assert_eq!(Since::parse("7"), None);
    }

    #[test]
    fn pipe_frames_round_trip_and_reject_noise() {
        let mut d = pipe::Decoder::default();
        let mut w = pipe::frame(pipe::OUTPUT, b"abc");
        w.extend(pipe::frame(99, b"future kind"));
        w.extend(pipe::frame(pipe::EXIT, br#"{"code":0}"#));
        for b in w.chunks(5) {
            d.push(b);
        }
        assert_eq!(d.pop().unwrap(), Some((pipe::OUTPUT, b"abc".to_vec())));
        assert_eq!(d.pop().unwrap(), Some((99, b"future kind".to_vec())));
        assert_eq!(d.pop().unwrap().unwrap().0, pipe::EXIT);
        assert_eq!(d.pop().unwrap(), None);
        let mut noise = pipe::Decoder::default();
        noise.push(b"Welcome to Ubuntu\r\n");
        assert!(noise.pop().is_err());
    }

    /// Round 1: banners that START like a frame ('P') fail at once, a
    /// version or reserved byte that is not ours fails, and nothing waits
    /// for 8 bytes to say so.
    #[test]
    fn pipe_header_is_checked_byte_by_byte() {
        for banner in [&b"PULSE-NO-PIPE\n"[..], b"Permission denied (publickey).\r\n", b"Pl", b"P\x01\x04\x01"] {
            let mut d = pipe::Decoder::default();
            d.push(banner);
            assert!(d.pop().is_err(), "{:?} must not parse as a frame", String::from_utf8_lossy(banner));
        }
        let mut v2 = pipe::frame(pipe::OUTPUT, b"x");
        v2[1] = 2;
        let mut d = pipe::Decoder::default();
        d.push(&v2);
        assert!(d.pop().is_err(), "a future version is refused, not misparsed");
        let mut short = pipe::Decoder::default();
        short.push(b"P\x01");
        assert_eq!(short.pop().unwrap(), None, "a valid prefix just waits");
    }

    /// Round 1: an oversized message is an error on the SENDING side (the
    /// u32 prefix never wraps), and large payloads go out as CHUNK frames.
    #[test]
    fn oversized_frames_are_refused_and_large_writes_chunk() {
        let big = H2C::Output(vec![0u8; MAX_FRAME as usize + 1]);
        assert!(encode(&big).is_err());
        let payload: Vec<u8> = (0..(CHUNK * 2 + 10)).map(|i| i as u8).collect();
        let w = pipe::frames(pipe::OUTPUT, &payload);
        let mut d = pipe::Decoder::default();
        d.push(&w);
        let mut got = Vec::new();
        let mut n = 0;
        while let Some((k, p)) = d.pop().unwrap() {
            assert_eq!(k, pipe::OUTPUT);
            assert!(p.len() <= CHUNK);
            got.extend(p);
            n += 1;
        }
        assert_eq!(n, 3);
        assert_eq!(got, payload);
        // A header announcing 32 MiB with nothing behind it is a short
        // frame, not a 32 MiB allocation.
        let mut hdr = (MAX_FRAME).to_le_bytes().to_vec();
        hdr.extend_from_slice(b"abc");
        assert!(read_frame::<H2C>(&mut &hdr[..]).is_err());
    }
}
