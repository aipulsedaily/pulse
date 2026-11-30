//! Phase 5: the framed pipe lane (`ssh -T`, no tty, no ConPTY). Not built
//! in this holder generation: refuse in-band so pulse.exe falls back to the
//! ConPTY lane immediately.

use std::io::Write;
use std::path::Path;

use pulse_hold::wire::pipe;

use super::attach::AttachArgs;

pub fn run(_run: &Path, _a: AttachArgs) -> i32 {
    let mut out = std::io::stdout();
    let _ = out.write_all(&pipe::frame(pipe::REFUSED, br#"{"reason":"pipe lane not supported by this holder"}"#));
    let _ = out.flush();
    5
}
