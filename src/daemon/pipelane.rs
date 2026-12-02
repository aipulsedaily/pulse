//! remote-persistence Phase 5: the framed pipe lane — a held Pulse ssh
//! terminal over `ssh -T` with piped stdio, no ConPTY in between.
//!
//! The remote attach client (`pulse-hold attach --pipe`) speaks
//! `pulse_hold::wire::pipe` frames. The session's VT stream (holder verbs
//! in-band, as on the tty lane) arrives in OUTPUT frames and is handed to
//! the ordinary session reader, so the mirror, journal, hooks and every
//! holder verb take exactly the path they take today. What changes is only
//! the transport: input goes out as INPUT frames, a resize is a RESIZE frame
//! (no ConPTY re-render), and nothing re-orders the stream.
//!
//! The lane is an ADAPTER behind portable-pty's own traits (`MasterPty`,
//! `Child`, `ChildKiller`), so `session::spawn` keeps one code path. Every
//! failure before the first OUTPUT frame (no key auth, no holder, a refusal,
//! a login banner where a frame should be, a timeout) returns `Err` and the
//! caller spawns the tty lane instead, in the same launch — the user sees
//! the session either way.

use std::io::{self, Read, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child as StdChild, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use portable_pty::{Child, ChildKiller, ExitStatus, MasterPty, PtySize};
use pulse_hold::wire::pipe;

/// How long the first frame may take (ssh's own ConnectTimeout is 10 s).
pub(crate) const HANDSHAKE: Duration = Duration::from_secs(20);

/// What the stdout pump hands the reader.
enum Msg {
    /// The attach client itself is reading stdin: HELLO may go now.
    Ready,
    /// Another client took the session over (by whom).
    Kicked(String),
    Output(Vec<u8>),
    /// The session ended with this code (ssh's own exit status follows).
    Exit(i32),
    Refused(String),
    /// Not pipe framing at all, or the pipe closed.
    Broken(String),
}

/// Why `connect` returned no live connection.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PipeFail {
    /// Use the tty lane, now. `hello_sent`: the attach client already had
    /// the HELLO — the holder may have started (or attached) a session for
    /// it before the lane broke.
    Fallback { why: String, hello_sent: bool },
    /// The session ENDED as the pipe connected: honored, never "fixed" by
    /// falling back to the tty lane (which would create a fresh shell).
    Ended { code: i32 },
    /// Another client took the session over before this one attached:
    /// "elsewhere", not a transport failure (and not taken back).
    Kicked { by: String },
}

/// A connection whose session is already over (`PipeFail::Ended` /
/// `Kicked`): the stream is empty and the "process" has exited with `code`
/// — the session ends through the ordinary exit path.
pub(crate) fn finished(code: u32, size: PtySize) -> PipeConn {
    let (_tx, rx) = mpsc::sync_channel::<Msg>(1);
    // `_tx` dropped: the reader sees a closed channel = end of stream.
    PipeConn {
        master: Box::new(DoneMaster { size: Mutex::new(size), reader: Mutex::new(Some(PipeReader { rx, pending: Vec::new(), at: 0 })) }),
        child: Box::new(DoneChild { code, at: Instant::now() }),
    }
}

/// How long a finished connection's "process" lives. Not a correctness
/// bound: an exit reported before the launch published the session is
/// deferred to the publication (the exit gate), and the verdict
/// (`hexit`/`hkick`) was recorded before this connection was returned
/// (`pipe_lane_connect`). It only keeps the brief session ordinary.
const DONE_AFTER: Duration = Duration::from_millis(1500);

struct DoneMaster {
    size: Mutex<PtySize>,
    reader: Mutex<Option<PipeReader>>,
}

impl MasterPty for DoneMaster {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        *self.size.lock() = size;
        Ok(())
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        Ok(*self.size.lock())
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        match self.reader.lock().take() {
            Some(r) => Ok(Box::new(r)),
            None => anyhow::bail!("the pipe lane has one reader"),
        }
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
        Ok(Box::new(io::sink()))
    }
}

#[derive(Debug, Clone)]
struct DoneChild {
    code: u32,
    at: Instant,
}

impl ChildKiller for DoneChild {
    fn kill(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

impl Child for DoneChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Ok((self.at.elapsed() >= DONE_AFTER).then(|| ExitStatus::with_exit_code(self.code)))
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        std::thread::sleep(DONE_AFTER.saturating_sub(self.at.elapsed()));
        Ok(ExitStatus::with_exit_code(self.code))
    }

    fn process_id(&self) -> Option<u32> {
        None
    }

    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        None
    }
}

/// One pipe-lane connection, ready for `session::spawn`.
pub(crate) struct PipeConn {
    pub master: Box<dyn MasterPty + Send>,
    pub child: Box<dyn Child + Send + Sync>,
}

/// Start `program args…` (an `ssh -T … 'sh -c …attach --pipe…'`), send
/// HELLO, and wait for the first frame. `Err` = use the tty lane.
pub(crate) fn connect(
    program: &str,
    args: &[String],
    hello: &pipe::PipeHello,
    size: PtySize,
    handshake: Duration,
) -> Result<PipeConn, PipeFail> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let early = |why: String| PipeFail::Fallback { why, hello_sent: false };
    // R15 (CD-4, Astra integration): the pipe lane's spawn point refuses
    // a network client in a test build (`session::test_no_network`).
    #[cfg(test)]
    super::session::test_no_network(&[program], args).map_err(|e| early(format!("ssh: {e}")))?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| early(format!("ssh: {e}")))?;
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        return Err(early("ssh stdio unavailable".into()));
    };
    let err_tail: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let tail = err_tail.clone();
        let mut stderr = stderr;
        let _ = std::thread::Builder::new().name("pipe-lane-stderr".into()).spawn(move || {
            let mut b = [0u8; 2048];
            while let Ok(n) = stderr.read(&mut b) {
                if n == 0 {
                    break;
                }
                let mut t = tail.lock();
                t.extend_from_slice(&b[..n]);
                let over = t.len().saturating_sub(2048);
                t.drain(..over);
            }
        });
    }
    // Bounded: a flood (or a hostile server) waits in the pipe — TCP
    // backpressure — instead of growing pulse.exe without limit.
    let (tx, rx): (SyncSender<Msg>, Receiver<Msg>) = mpsc::sync_channel(64);
    let _ = std::thread::Builder::new().name("pipe-lane-rx".into()).spawn(move || {
        let mut stdout = stdout;
        let mut dec = pipe::Decoder::default();
        let mut b = vec![0u8; 64 * 1024];
        loop {
            loop {
                match dec.pop() {
                    Ok(Some((pipe::OUTPUT, p))) => {
                        if tx.send(Msg::Output(p)).is_err() {
                            return;
                        }
                    }
                    Ok(Some((pipe::EXIT, p))) => {
                        let code = serde_json::from_slice::<serde_json::Value>(&p)
                            .ok()
                            .and_then(|v| v["code"].as_i64())
                            .unwrap_or(0) as i32;
                        let _ = tx.send(Msg::Exit(code));
                    }
                    Ok(Some((pipe::READY, _))) => {
                        let _ = tx.send(Msg::Ready);
                    }
                    Ok(Some((pipe::KICKED, p))) => {
                        let by = serde_json::from_slice::<serde_json::Value>(&p)
                            .ok()
                            .and_then(|v| v["by"].as_str().map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect()))
                            .unwrap_or_default();
                        let _ = tx.send(Msg::Kicked(by));
                    }
                    Ok(Some((pipe::REFUSED, p))) => {
                        let why = serde_json::from_slice::<serde_json::Value>(&p)
                            .ok()
                            .and_then(|v| v["reason"].as_str().map(str::to_string))
                            .unwrap_or_else(|| "refused".into());
                        let _ = tx.send(Msg::Refused(why));
                        return;
                    }
                    Ok(Some(_)) => {} // PONG, or a kind from a newer holder
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx.send(Msg::Broken(e));
                        return;
                    }
                }
            }
            match stdout.read(&mut b) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(Msg::Broken("the pipe closed".into()));
                    return;
                }
                Ok(n) => dec.push(&b[..n]),
            }
        }
    });
    let t0 = Instant::now();
    let next = |rx: &Receiver<Msg>| match rx.recv_timeout(handshake.saturating_sub(t0.elapsed())) {
        Ok(m) => Ok(m),
        Err(RecvTimeoutError::Timeout) => Err("no answer in time".to_string()),
        Err(RecvTimeoutError::Disconnected) => Err("the pipe closed".to_string()),
    };
    // 1. The client says it is there; only then does the secret go out —
    //    never blind into whatever else might be reading stdin.
    let ready = match next(&rx) {
        Ok(Msg::Ready) => Ok(()),
        Ok(Msg::Refused(why)) => Err(format!("the holder refused the pipe lane: {why}")),
        Ok(Msg::Broken(why)) | Err(why) => Err(why),
        Ok(_) => Err("no READY from the attach client".to_string()),
    };
    let mut hello_sent = false;
    let first = match ready {
        Ok(()) => {
            let hello_json = serde_json::to_vec(hello).unwrap_or_default();
            if stdin.write_all(&pipe::frame(pipe::HELLO, &hello_json)).and_then(|_| stdin.flush()).is_err() {
                Err("ssh closed its stdin".to_string())
            } else {
                hello_sent = true;
                // 2. The first frame decides.
                next(&rx)
            }
        }
        Err(e) => Err(e),
    };
    let fail = |child: &mut StdChild, why: String| {
        let _ = child.kill();
        let _ = child.wait();
        let tail = String::from_utf8_lossy(&err_tail.lock()).trim().to_string();
        let tail = tail.lines().last().unwrap_or("").to_string();
        let why = if tail.is_empty() { why } else { format!("{why} ({tail})") };
        PipeFail::Fallback { why, hello_sent }
    };
    let pending = match first {
        Ok(Msg::Output(b)) => b,
        Ok(Msg::Refused(why)) => return Err(fail(&mut child, format!("the holder refused the pipe lane: {why}"))),
        Ok(Msg::Exit(code)) => {
            let _ = fail(&mut child, String::new());
            return Err(PipeFail::Ended { code });
        }
        Ok(Msg::Kicked(by)) => {
            let _ = fail(&mut child, String::new());
            return Err(PipeFail::Kicked { by });
        }
        Ok(Msg::Ready) => return Err(fail(&mut child, "a second READY".to_string())),
        Ok(Msg::Broken(why)) | Err(why) => return Err(fail(&mut child, why)),
    };
    let stdin = Arc::new(Mutex::new(stdin));
    let pid = child.id();
    // The killer holds its OWN handle to this process (never a pid that
    // Windows may hand to another process once ssh has exited).
    let handle = child.as_handle().try_clone_to_owned().map(Arc::new).map_err(|e| fail(&mut child, format!("process handle: {e}")))?;
    let master = PipeMaster {
        stdin: stdin.clone(),
        size: Mutex::new(size),
        reader: Mutex::new(Some(PipeReader { rx, pending, at: 0 })),
    };
    Ok(PipeConn {
        master: Box::new(master),
        child: Box::new(PipeChild { child, pid, handle }),
    })
}

struct PipeReader {
    rx: Receiver<Msg>,
    pending: Vec<u8>,
    at: usize,
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.at < self.pending.len() {
                let n = buf.len().min(self.pending.len() - self.at);
                buf[..n].copy_from_slice(&self.pending[self.at..self.at + n]);
                self.at += n;
                return Ok(n);
            }
            match self.rx.recv() {
                Ok(Msg::Output(b)) => {
                    self.pending = b;
                    self.at = 0;
                }
                // The session's end is ssh's exit (the watcher thread); the
                // stream simply ends after it.
                Ok(Msg::Exit(_) | Msg::Ready) => {}
                Ok(Msg::Kicked(_) | Msg::Refused(_) | Msg::Broken(_)) | Err(_) => return Ok(0),
            }
        }
    }
}

/// Input bytes, one INPUT frame per write.
struct FrameWriter {
    stdin: Arc<Mutex<ChildStdin>>,
}

impl Write for FrameWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // Any size (a large paste): CHUNK-sized frames, never one the
        // client must refuse.
        self.stdin.lock().write_all(&pipe::frames(pipe::INPUT, buf))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdin.lock().flush()
    }
}

struct PipeMaster {
    /// The pipe child's stdin, shared by the session's input writer
    /// (`FrameWriter`) and its resizes. LOCK SCOPE (R11): a per-session LEAF
    /// held across ONE blocking pipe write — an input frame series or one
    /// resize frame, plus its flush — so frames never interleave. Taken
    /// under that session's `Session.writer` (input) or `Session.master`
    /// (resize), never under a global lock; nothing is acquired under it.
    /// It blocks only while the child (ssh) is not draining its stdin, and
    /// then only this session's typing and resizes wait — a resize behind a
    /// large paste waits for that paste's frames.
    stdin: Arc<Mutex<ChildStdin>>,
    size: Mutex<PtySize>,
    reader: Mutex<Option<PipeReader>>,
}

impl MasterPty for PipeMaster {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        *self.size.lock() = size;
        let body = serde_json::json!({ "cols": size.cols, "rows": size.rows }).to_string();
        let mut w = self.stdin.lock();
        w.write_all(&pipe::frame(pipe::RESIZE, body.as_bytes()))?;
        w.flush()?;
        Ok(())
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        Ok(*self.size.lock())
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        match self.reader.lock().take() {
            Some(r) => Ok(Box::new(r)),
            None => anyhow::bail!("the pipe lane has one reader"),
        }
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
        Ok(Box::new(FrameWriter { stdin: self.stdin.clone() }))
    }
}

#[derive(Debug)]
struct PipeChild {
    child: StdChild,
    pid: u32,
    handle: Arc<OwnedHandle>,
}

/// Kills through a duplicated process HANDLE (the watcher thread owns the
/// `Child` inside `wait`). A handle keeps naming the same process even
/// after it exited — a raw pid could name a stranger by then.
#[derive(Debug, Clone)]
struct HandleKiller {
    handle: Arc<OwnedHandle>,
}

impl ChildKiller for HandleKiller {
    fn kill(&mut self) -> io::Result<()> {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::TerminateProcess;
        // SAFETY: the handle is owned (and kept open) by this killer.
        unsafe { TerminateProcess(HANDLE(self.handle.as_raw_handle()), 1).map_err(io::Error::other) }
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

impl ChildKiller for PipeChild {
    fn kill(&mut self) -> io::Result<()> {
        self.child.kill()
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(HandleKiller { handle: self.handle.clone() })
    }
}

fn status(s: std::process::ExitStatus) -> ExitStatus {
    ExitStatus::with_exit_code(s.code().unwrap_or(1) as u32)
}

impl Child for PipeChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Ok(self.child.try_wait()?.map(status))
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().map(status)
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        Some(AsRawHandle::as_raw_handle(&self.child))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reader yields OUTPUT payloads in order and ends at a refusal or
    /// a broken stream; an EXIT frame does not end it early.
    #[test]
    fn reader_concatenates_output_and_ends_cleanly() {
        let (tx, rx) = mpsc::sync_channel(16);
        tx.send(Msg::Output(b"world".to_vec())).unwrap();
        tx.send(Msg::Exit(0)).unwrap();
        tx.send(Msg::Output(b"!".to_vec())).unwrap();
        tx.send(Msg::Broken("closed".into())).unwrap();
        let mut r = PipeReader { rx, pending: b"hello ".to_vec(), at: 0 };
        let mut all = Vec::new();
        r.read_to_end(&mut all).unwrap();
        assert_eq!(all, b"hello world!");
    }

    /// Emit `bytes` on stdout from a real child process.
    fn emitter(bytes: &[u8]) -> Vec<String> {
        let list: Vec<String> = bytes.iter().map(|b| b.to_string()).collect();
        vec![
            "-NoProfile".into(),
            "-Command".into(),
            format!(
                "$o=[Console]::OpenStandardOutput(); $b=[byte[]]@({}); $o.Write($b,0,$b.Length); $o.Flush(); Start-Sleep -Milliseconds 1500",
                list.join(",")
            ),
        ]
    }

    /// The tty-lane fallback is the default answer: noise where a frame
    /// should be (a login banner, `PULSE-NO-PIPE`), a closed pipe and a
    /// refusal all fail the handshake; only an OUTPUT frame connects.
    #[test]
    fn handshake_connects_only_on_output() {
        let size = PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 };
        let hello = pipe::PipeHello::default();
        let t = Duration::from_secs(15);
        let fallback = |r: Result<PipeConn, PipeFail>| match r {
            Err(PipeFail::Fallback { why, hello_sent }) => Some((why, hello_sent)),
            _ => None,
        };
        let noise = connect("cmd.exe", &["/C".into(), "echo PULSE-NO-PIPE".into()], &hello, size, t);
        assert_eq!(fallback(noise).map(|f| f.1), Some(false), "a non-frame line must fall back (no HELLO sent)");
        let silent = connect("cmd.exe", &["/C".into(), "exit 0".into()], &hello, size, t);
        assert!(fallback(silent).is_some(), "a closed pipe must fall back");
        let refused = connect(
            "powershell.exe",
            &emitter(&pipe::frame(pipe::REFUSED, br#"{"reason":"test"}"#)),
            &hello,
            size,
            t,
        );
        assert!(fallback(refused).is_some_and(|(w, _)| w.contains("test")), "a refusal falls back, with its reason");
        // OUTPUT without READY first: the secret would have gone out blind.
        let blind = connect("powershell.exe", &emitter(&pipe::frame(pipe::OUTPUT, b"hi")), &hello, size, t);
        assert!(blind.is_err(), "no HELLO before the client said READY");
        let mut ok_stream = pipe::frame(pipe::READY, b"{}");
        ok_stream.extend(pipe::frame(pipe::OUTPUT, b"hi"));
        let ok = connect("powershell.exe", &emitter(&ok_stream), &hello, size, t).expect("READY then OUTPUT connects");
        let mut r = ok.master.try_clone_reader().unwrap();
        let mut b = [0u8; 2];
        r.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"hi");
    }

    /// Round 2 (B6): a session that ENDED (or was taken over) as the pipe
    /// connected is reported as exactly that — never a transport failure
    /// that falls back to the tty lane (which would create a fresh shell or
    /// take the session back). A failure after HELLO says so (the holder
    /// may have started a session for it).
    #[test]
    fn immediate_exit_and_kick_are_not_fallbacks() {
        let size = PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 };
        let hello = pipe::PipeHello::default();
        let t = Duration::from_secs(15);
        let mut ended = pipe::frame(pipe::READY, b"{}");
        ended.extend(pipe::frame(pipe::EXIT, br#"{"code":7}"#));
        let r = connect("powershell.exe", &emitter(&ended), &hello, size, t);
        assert_eq!(r.err(), Some(PipeFail::Ended { code: 7 }));
        let mut kicked = pipe::frame(pipe::READY, b"{}");
        kicked.extend(pipe::frame(pipe::KICKED, br#"{"by":"laptop"}"#));
        let r = connect("powershell.exe", &emitter(&kicked), &hello, size, t);
        assert_eq!(r.err(), Some(PipeFail::Kicked { by: "laptop".into() }));
        let mut late = pipe::frame(pipe::READY, b"{}");
        late.extend(pipe::frame(pipe::REFUSED, br#"{"reason":"x"}"#));
        let r = connect("powershell.exe", &emitter(&late), &hello, size, t);
        assert!(matches!(r.err(), Some(PipeFail::Fallback { hello_sent: true, .. })));
        // The finished connection: an empty stream and an exited child.
        let mut done = finished(7, size);
        let mut all = Vec::new();
        done.master.try_clone_reader().unwrap().read_to_end(&mut all).unwrap();
        assert!(all.is_empty());
        assert_eq!(done.child.wait().unwrap().exit_code(), 7);
    }
}
