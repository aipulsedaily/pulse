//! Phase 5: the framed pipe lane (`ssh -T`, no tty, no ConPTY). pulse.exe
//! speaks `wire::pipe` frames on this process's stdin/stdout: HELLO (the
//! secret and size), INPUT, RESIZE, PING one way; OUTPUT, EXIT, PONG,
//! REFUSED the other. The session's VT stream (holder verbs included,
//! in-band, exactly as on the tty lane) rides OUTPUT frames, so nothing
//! downstream in Pulse changes — only the transport does.
//!
//! Anything that goes wrong before the first OUTPUT frame is a REFUSED
//! frame (exit 5): pulse.exe then falls back to the tty lane at once. There
//! is no tty here to fall back to a plain shell on.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pulse_hold::wire::{self, pipe, AttachReq, C2H, H2C};
use pulse_hold::PROTO;

use super::attach::{connect_until, handshake_on, peer_label, spawn_holder, AttachArgs, Handshake, HANDSHAKE_WAIT};

/// How long the client waits for pulse.exe's HELLO.
const HELLO_WAIT: Duration = Duration::from_secs(20);

type Out = Arc<Mutex<io::Stdout>>;

fn send(out: &Out, kind: u8, payload: &[u8]) -> bool {
    let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
    o.write_all(&pipe::frame(kind, payload)).and_then(|_| o.flush()).is_ok()
}

/// The rc prepared for a fresh shell (it holds the hook token) is ours to
/// remove when no shell will ever read it.
fn drop_rc_file() {
    if let Ok(rc) = std::env::var("TC_RC") {
        if !rc.is_empty() && Path::new(&rc).is_file() {
            let _ = std::fs::remove_file(&rc);
        }
    }
}

fn refuse(out: &Out, why: &str) -> i32 {
    drop_rc_file();
    let body = serde_json::json!({ "reason": why }).to_string();
    send(out, pipe::REFUSED, body.as_bytes());
    5
}

/// Output of any size, as CHUNK-sized OUTPUT frames under one lock hold.
fn send_output(out: &Out, bytes: &[u8]) -> bool {
    let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
    o.write_all(&pipe::frames(pipe::OUTPUT, bytes)).and_then(|_| o.flush()).is_ok()
}

/// Read frames from stdin until HELLO (anything else first is refused).
fn read_hello(stdin: &mut io::Stdin, dec: &mut pipe::Decoder) -> Result<pipe::PipeHello, String> {
    let deadline = Instant::now() + HELLO_WAIT;
    let mut b = [0u8; 4096];
    loop {
        match dec.pop() {
            Ok(Some((pipe::HELLO, payload))) if payload.len() <= pipe::HELLO_MAX => {
                return serde_json::from_slice(&payload).map_err(|e| format!("bad hello: {e}"));
            }
            Ok(Some((kind, _))) => return Err(format!("frame {kind} before hello")),
            Ok(None) if dec.len() > pipe::HEADER + pipe::HELLO_MAX => return Err("hello too large".into()),
            Ok(None) => {}
            Err(e) => return Err(e),
        }
        if Instant::now() >= deadline {
            return Err("no hello from Pulse".into());
        }
        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        let left = deadline.saturating_duration_since(Instant::now());
        if unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(1000) as i32) } <= 0 {
            continue;
        }
        match stdin.read(&mut b) {
            Ok(0) | Err(_) => return Err("Pulse closed the pipe".into()),
            Ok(n) => dec.push(&b[..n]),
        }
    }
}

pub fn run(run: &Path, a: AttachArgs) -> i32 {
    run_with(run, a, HANDSHAKE_WAIT)
}

/// `run`, its handshake bounded by `handshake` (`HANDSHAKE_WAIT` in
/// production; tests shorten it).
pub(super) fn run_with(run: &Path, a: AttachArgs, handshake: Duration) -> i32 {
    let out: Out = Arc::new(Mutex::new(io::stdout()));
    // The secret will sit in this process's memory.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    // Say we are here FIRST: Pulse sends HELLO (the secret) only once the
    // attach client itself is reading stdin — never blind into whatever
    // else might be (a ForceCommand, a recording logger, an rc file).
    if !send(&out, pipe::READY, b"{}") {
        return 255;
    }
    let mut stdin = io::stdin();
    let mut dec = pipe::Decoder::default();
    let hello = match read_hello(&mut stdin, &mut dec) {
        Ok(h) => h,
        Err(e) => return refuse(&out, &e),
    };
    let secret: [u8; 32] = match pulse_hold::unhex(&hello.secret).and_then(|v| v.try_into().ok()) {
        Some(s) => s,
        None => return refuse(&out, "no session secret in the hello"),
    };
    // The token rides HELLO (stdin, encrypted); the command line's
    // PULSE_HTOK is only a nonce and is never trusted for verbs.
    let htok = hello.htok.clone();
    if htok.is_empty() || htok.len() > 64 || !htok.bytes().all(|b| b.is_ascii_hexdigit()) {
        return refuse(&out, "no holder token");
    }
    let (cols, rows) = if hello.cols > 0 && hello.rows > 0 { (hello.cols, hello.rows) } else { (80, 24) };
    let (cols, rows) = pulse_hold::engine::clamp_size(cols, rows);
    // No pty request on `ssh -T`: sshd set no TERM. A session created here
    // gets the terminal Pulse emulates (the tty lane's ssh sends the same).
    if std::env::var("TERM").map_or(true, |t| t.is_empty() || t == "dumb") {
        let ok = !hello.term.is_empty() && hello.term.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        std::env::set_var("TERM", if ok { hello.term.as_str() } else { "xterm-256color" });
    }
    let sock = run.join(format!("{}.sock", a.id));
    let mut created_here = false;
    // R16 (A7, Astra 11b): ONE deadline per handshake (see `attach_tty`).
    let mut until = Instant::now() + handshake;
    let stream = match connect_until(&sock, until) {
        Ok(s) => s,
        // R15 (A10): only a PROVEN absence creates (see `attach_tty`).
        Err(e) if super::ctl::connect_verdict(&Err(io::Error::new(e.kind(), ""))) != super::ctl::Liveness::Stale => {
            return refuse(&out, &format!("the session's socket could not be checked ({e})"));
        }
        Err(_) if a.create => {
            match spawn_holder(run, &a, cols, rows, secret, super::attach::READY_WAIT) {
                Ok(c) => created_here = c,
                Err(e) => return refuse(&out, &format!("could not start the session holder: {e}")),
            }
            until = Instant::now() + handshake;
            match connect_until(&sock, until) {
                Ok(s) => s,
                Err(e) => return refuse(&out, &format!("holder socket: {e}")),
            }
        }
        // R16 (A10): attach-only (see `attach_tty`): absent only when
        // proven under the reservation — REFUSED with `"absent":true` and
        // `ATTACH_ABSENT_RC`; otherwise an ordinary refusal.
        Err(e) => {
            return match super::attach::proven_absent(run, &a.id) {
                Ok(()) => {
                    drop_rc_file();
                    let body = serde_json::json!({ "reason": format!("no session {} on this host ({e})", a.id), "absent": true }).to_string();
                    send(&out, pipe::REFUSED, body.as_bytes());
                    pulse_hold::verbs::ATTACH_ABSENT_RC
                }
                Err(why) => refuse(&out, &format!("session {} not reachable and not proven gone ({why})", a.id)),
            };
        }
    };
    let req = AttachReq {
        proto: PROTO,
        cols,
        rows,
        since: a.since.clone(),
        htok,
        secret: secret.to_vec(),
        agent_sock: std::env::var("SSH_AUTH_SOCK").ok(),
        peer: peer_label(),
        pipe: true,
    };
    let (Ok(mut w), Ok(mut rd)) = (stream.try_clone(), stream.try_clone()) else {
        return refuse(&out, "socket clone failed");
    };
    // R15 (A10): the handshake is bounded (a wedged holder never answers);
    // R16 (A7): by the one deadline its connect counted against.
    match handshake_on(&stream, req, until) {
        Ok(H2C::Output(b)) => {
            if !send_output(&out, &b) {
                return 255;
            }
        }
        Err(Handshake::TimedOut) => {
            return refuse(&out, "the session holder did not answer in time (alive but not answering — not known gone)");
        }
        Ok(H2C::Refused(r)) => return refuse(&out, &format!("holder refused: {r}")),
        Ok(H2C::Exit(c)) => {
            send(&out, pipe::EXIT, serde_json::json!({ "code": c }).to_string().as_bytes());
            return c;
        }
        _ => return refuse(&out, "unexpected holder reply"),
    }
    if !created_here {
        if let Ok(rc) = std::env::var("TC_RC") {
            if !rc.is_empty() && Path::new(&rc).is_file() {
                let _ = std::fs::remove_file(&rc);
            }
        }
    }
    // (This build was marked used, and is held, since `cmd_attach` began.)
    std::thread::spawn(|| {
        let _ = super::ctl::gc();
    });
    // pulse.exe → holder.
    {
        let out = out.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 16 * 1024];
            loop {
                loop {
                    let msg = match dec.pop() {
                        Ok(Some((pipe::INPUT, p))) => Some(C2H::Input(p)),
                        Ok(Some((pipe::RESIZE, p))) => serde_json::from_slice::<serde_json::Value>(&p)
                            .ok()
                            .and_then(|v| {
                                let c = u16::try_from(v["cols"].as_u64()?).ok()?;
                                let r = u16::try_from(v["rows"].as_u64()?).ok()?;
                                Some((c, r))
                            })
                            .filter(|(c, r)| *c > 0 && *r > 0)
                            .map(|(c, r)| {
                                let (cols, rows) = pulse_hold::engine::clamp_size(c, r);
                                C2H::Resize { cols, rows }
                            }),
                        Ok(Some((pipe::PING, p))) => {
                            send(&out, pipe::PONG, &p[..p.len().min(pipe::PING_MAX)]);
                            None
                        }
                        Ok(Some(_)) => None, // a kind from a newer Pulse
                        Ok(None) => break,
                        Err(_) => {
                            let _ = wire::write_frame(&mut w, &C2H::Detach);
                            return;
                        }
                    };
                    if let Some(m) = msg {
                        if wire::write_frame(&mut w, &m).is_err() {
                            return;
                        }
                    }
                }
                match stdin.read(&mut b) {
                    Ok(0) | Err(_) => {
                        let _ = wire::write_frame(&mut w, &C2H::Detach);
                        return;
                    }
                    Ok(n) => dec.push(&b[..n]),
                }
            }
        });
    }
    // holder → pulse.exe.
    loop {
        match wire::read_frame::<H2C>(&mut rd) {
            Ok(H2C::Output(b)) => {
                if !send_output(&out, &b) {
                    return 255;
                }
            }
            Ok(H2C::Exit(c)) => {
                send(&out, pipe::EXIT, serde_json::json!({ "code": c }).to_string().as_bytes());
                return c;
            }
            Ok(H2C::Kicked(by)) => {
                send(&out, pipe::KICKED, serde_json::json!({ "by": by }).to_string().as_bytes());
                return 4;
            }
            Ok(_) => {}
            Err(_) => return 255, // holder gone
        }
    }
}
