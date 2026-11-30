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
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child as StdChild, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use portable_pty::{Child, ChildKiller, ExitStatus, MasterPty, PtySize};
use pulse_hold::wire::pipe;

/// How long the first frame may take (ssh's own ConnectTimeout is 10 s).
pub(crate) const HANDSHAKE: Duration = Duration::from_secs(20);

/// What the stdout pump hands the reader.
enum Msg {
    Output(Vec<u8>),
    /// The session ended (its code is ssh's own exit status).
    Exit,
    Refused(String),
    /// Not pipe framing at all, or the pipe closed.
    Broken(String),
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
) -> Result<PipeConn, String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("ssh: {e}"))?;
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        return Err("ssh stdio unavailable".into());
    };
    let hello_json = serde_json::to_vec(hello).unwrap_or_default();
    if stdin.write_all(&pipe::frame(pipe::HELLO, &hello_json)).and_then(|_| stdin.flush()).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return Err("ssh closed its stdin".into());
    }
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
    let (tx, rx) = mpsc::channel::<Msg>();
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
                    Ok(Some((pipe::EXIT, _))) => {
                        let _ = tx.send(Msg::Exit);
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
    let first = loop {
        match rx.recv_timeout(handshake.saturating_sub(t0.elapsed())) {
            Ok(Msg::Exit) => continue, // only after output; ignore here
            Ok(m) => break Ok(m),
            Err(RecvTimeoutError::Timeout) => break Err("no answer in time".to_string()),
            Err(RecvTimeoutError::Disconnected) => break Err("the pipe closed".to_string()),
        }
    };
    let fail = |child: &mut StdChild, why: String| {
        let _ = child.kill();
        let _ = child.wait();
        let tail = String::from_utf8_lossy(&err_tail.lock()).trim().to_string();
        let tail = tail.lines().last().unwrap_or("").to_string();
        if tail.is_empty() {
            why
        } else {
            format!("{why} ({tail})")
        }
    };
    let pending = match first {
        Ok(Msg::Output(b)) => b,
        Ok(Msg::Refused(why)) => return Err(fail(&mut child, format!("the holder refused the pipe lane: {why}"))),
        Ok(Msg::Broken(why)) | Err(why) => return Err(fail(&mut child, why)),
        Ok(Msg::Exit) => unreachable!("skipped above"),
    };
    let stdin = Arc::new(Mutex::new(stdin));
    let pid = child.id();
    let master = PipeMaster {
        stdin: stdin.clone(),
        size: Mutex::new(size),
        reader: Mutex::new(Some(PipeReader { rx, pending, at: 0 })),
    };
    Ok(PipeConn {
        master: Box::new(master),
        child: Box::new(PipeChild { child, pid }),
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
                Ok(Msg::Exit) => {}
                Ok(Msg::Refused(_) | Msg::Broken(_)) | Err(_) => return Ok(0),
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
        self.stdin.lock().write_all(&pipe::frame(pipe::INPUT, buf))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdin.lock().flush()
    }
}

struct PipeMaster {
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
}

/// Kills by pid (the watcher thread owns the `Child` inside `wait`).
#[derive(Debug, Clone)]
struct PidKiller {
    pid: u32,
}

fn terminate(pid: u32) -> io::Result<()> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: plain Win32 calls on a pid this module started; the handle is
    // closed on every path.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, false, pid).map_err(io::Error::other)?;
        let r = TerminateProcess(h, 1).map_err(io::Error::other);
        let _ = CloseHandle(h);
        r
    }
}

impl ChildKiller for PidKiller {
    fn kill(&mut self) -> io::Result<()> {
        terminate(self.pid)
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
        Box::new(PidKiller { pid: self.pid })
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
        let (tx, rx) = mpsc::channel();
        tx.send(Msg::Output(b"world".to_vec())).unwrap();
        tx.send(Msg::Exit).unwrap();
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
        let noise = connect("cmd.exe", &["/C".into(), "echo PULSE-NO-PIPE".into()], &hello, size, t);
        assert!(noise.is_err(), "a non-frame line must fall back");
        let silent = connect("cmd.exe", &["/C".into(), "exit 0".into()], &hello, size, t);
        assert!(silent.is_err(), "a closed pipe must fall back");
        let refused = connect(
            "powershell.exe",
            &emitter(&pipe::frame(pipe::REFUSED, br#"{"reason":"test"}"#)),
            &hello,
            size,
            t,
        );
        assert!(refused.err().is_some_and(|e| e.contains("test")), "a refusal falls back, with its reason");
        let ok = connect("powershell.exe", &emitter(&pipe::frame(pipe::OUTPUT, b"hi")), &hello, size, t)
            .expect("an OUTPUT frame connects");
        let mut r = ok.master.try_clone_reader().unwrap();
        let mut b = [0u8; 2];
        r.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"hi");
    }
}
