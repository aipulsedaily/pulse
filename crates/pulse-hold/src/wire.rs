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
    Attach(AttachReq),
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    /// Session metadata as one JSON line (no secret needed: no content).
    Ls,
    /// The mirror's visible screen as text (debug/harness; needs the secret).
    Screen { secret: Vec<u8> },
    /// End the session: the holder closes the PTY master, which hangs up
    /// every process on it (root-owned ones included).
    Kill,
    /// The client is leaving on purpose (the session keeps running).
    Detach,
    /// Live-upgrade handoff request (Phase 5): pass the master fd to the
    /// sender over SCM_RIGHTS.
    Handoff { secret: Vec<u8> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum H2C {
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

pub fn encode<T: Serialize>(m: &T) -> std::io::Result<Vec<u8>> {
    let body = bincode::serialize(m).map_err(io_err)?;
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
    let mut buf = vec![0u8; n as usize];
    r.read_exact(&mut buf)?;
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
    pub const HEADER: usize = 8;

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
    }

    pub fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(HEADER + payload.len());
        v.extend_from_slice(&[MAGIC, VERSION, kind, 0]);
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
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

        pub fn pop(&mut self) -> Result<Option<(u8, Vec<u8>)>, String> {
            if self.buf.len() < HEADER {
                return Ok(None);
            }
            if self.buf[0] != MAGIC {
                return Err(format!("not a pipe frame (first byte {:#04x})", self.buf[0]));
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
}
