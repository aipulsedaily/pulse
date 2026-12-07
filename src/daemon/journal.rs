//! Append-only per-terminal output journal.
//!
//! Every byte a terminal emits is appended here as it happens, so scrollback
//! survives daemon restarts and reboots. On attach, the tail is replayed into
//! the client's VT parser to reconstruct the screen exactly.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::Instant;
use uuid::Uuid;

use crate::state::journals_dir;

/// Compact once the journal grows past this.
const MAX_LEN: u64 = 8 * 1024 * 1024;
/// After compaction, keep roughly this much tail.
const COMPACT_KEEP: u64 = 4 * 1024 * 1024;
/// How much tail to replay to a newly attached client.
const REPLAY_MAX: u64 = 2 * 1024 * 1024;

// NOTE (perf-wave-1): a write-behind buffer here (batch appends, flush on the
// 250ms tick) was tried and REVERTED: it broke the crash-durability contract
// probe `compact_crash` pins — a hard TerminateProcess must not lose bytes
// the daemon already ingested, and write()-per-append puts them in the OS
// page cache where a process kill can't touch them. The reader→ingest
// pipeline (session.rs) already coalesces appends into ≤64KiB batches, so
// per-append write() costs ~57ms per 50MB flood — not worth the contract.

/// An out-of-lock sync in flight: the duplicated handle, and the length and
/// revision it covers.
pub struct SyncTicket {
    pub file: File,
    pub upto: u64,
    pub rev: u64,
}

pub struct Journal {
    path: PathBuf,
    file: File,
    len: u64,
    /// Total bytes ever dropped from the head by compaction, so
    /// `absolute_len()` is a monotonic stream offset since journal birth.
    /// Block records key on these offsets and never need rewriting when the
    /// file is compacted. Survives daemon restarts via the blocks sidecar
    /// (NOT the journal file); a missing sidecar means base=0, which is safe:
    /// pre-feature journals have no block records to misalign.
    base: u64,
    /// Bytes appended since the last fsync; the flush thread syncs only when set.
    dirty: bool,
    /// A write failed since the last time the error was reported.
    new_error: bool,
    /// A sync failure was already logged (log once per failure run — a dying
    /// disk would otherwise spam every 2s tick). Reset by the next success.
    sync_err_logged: bool,
    /// When the most recent append happened (drives the burst-end flush).
    last_append: Instant,
    /// When the journal was last fsync'd (bounds sustained-output exposure).
    last_sync: Instant,
    /// Bumped whenever the file is REWRITTEN rather than appended to
    /// (splice, compaction): a durability watermark taken before a rewrite
    /// says nothing about the bytes after it.
    revision: u64,
    /// J6: the absolute length a COMPLETED, successful sync covers, in the
    /// current revision. `dirty == false` only says no sync needs STARTING
    /// (one may still be in flight, and may still fail); durability is
    /// certified from this alone.
    synced: u64,
    /// TEST ONLY: the next certify reports its fsync as failed.
    #[cfg(test)]
    pub(crate) fail_sync_for_test: bool,
    /// TEST ONLY: the handle cannot be duplicated (the degraded in-lock
    /// sync path).
    #[cfg(test)]
    pub(crate) fail_clone_for_test: bool,
    /// TEST ONLY: the next certify's out-of-lock sync announces itself on
    /// the first channel and waits on the second before it completes.
    #[cfg(test)]
    pub(crate) sync_gate_for_test: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    /// TEST ONLY: a rewrite (splice/compaction) lands while the certify's
    /// fsync runs with no lock held.
    #[cfg(test)]
    pub(crate) rewrite_during_sync_for_test: bool,
    /// TEST ONLY: a splice fails right after the truncation (1) or after
    /// half of its append (2).
    #[cfg(test)]
    pub(crate) fail_splice_for_test: u8,
}

/// K9: a splice's new journal is built under a name unique to this process
/// (`<id>.log.<pid>.<n>.tmp`): a crash mid-build leaves a file the startup
/// sweep (`privfile::sweep_leftover_temps`, another pid's temp) removes, and
/// `Journal::delete` removes with the journal.
fn splice_temp_path(path: &std::path::Path) -> PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

fn journal_path(id: Uuid) -> PathBuf {
    journals_dir().join(format!("{id}.log"))
}

impl Journal {
    pub fn open(id: Uuid, base: u64) -> anyhow::Result<Self> {
        std::fs::create_dir_all(journals_dir())?;
        Self::open_path(journal_path(id), base)
    }

    /// `open` with an explicit path — the id→path mapping factored out so
    /// unit tests can run against a temp file instead of the data dir.
    pub(crate) fn open_path(path: PathBuf, base: u64) -> anyhow::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            path,
            file,
            len,
            // What is on disk at open is what survived: the durable start.
            synced: base + len,
            base,
            dirty: false,
            new_error: false,
            sync_err_logged: false,
            last_append: Instant::now(),
            last_sync: Instant::now(),
            revision: 0,
            #[cfg(test)]
            fail_sync_for_test: false,
            #[cfg(test)]
            fail_clone_for_test: false,
            #[cfg(test)]
            sync_gate_for_test: None,
            #[cfg(test)]
            rewrite_during_sync_for_test: false,
            #[cfg(test)]
            fail_splice_for_test: 0,
        })
    }

    /// Absolute stream offset of the next appended byte: monotonic since the
    /// journal's birth, unaffected by compaction.
    pub fn absolute_len(&self) -> u64 {
        self.base + self.len
    }

    /// Absolute offset of the oldest byte the file still holds (everything
    /// before it was compacted away). r2-06 follow-up: offset scans clamp to
    /// it — `read_range` returns bytes from here for any older start.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// Appends `bytes`; returns `Some(new base)` when the append triggered a
    /// compaction, so the caller can evict block records that now point
    /// before the file's head (forwarded AFTER the journal lock is released —
    /// the blocks lock is a leaf).
    pub fn append(&mut self, bytes: &[u8]) -> Option<u64> {
        match self.file.write_all(bytes) {
            Ok(()) => {
                self.len += bytes.len() as u64;
                self.dirty = true;
                self.last_append = Instant::now();
            }
            Err(e) => {
                log::error!("journal append failed for {:?}: {e}", self.path);
                self.new_error = true;
                // R4-F5: write_all may have written a PREFIX of the batch
                // (it loops in chunks; disk-full mid-loop is the realistic
                // trigger), leaving the file LONGER than `base + len` says —
                // every later block record's start_off would then point
                // before its true position until the next compaction
                // resyncs. Resync `len` to the file now instead.
                if let Ok(meta) = self.file.metadata() {
                    if meta.len() != self.len {
                        self.len = meta.len();
                        // Those prefix bytes are real appended output:
                        // they need the same fsync coverage.
                        self.dirty = true;
                        self.last_append = Instant::now();
                    }
                }
            }
        }
        if self.len > MAX_LEN {
            match self.compact() {
                Ok(()) => return Some(self.base),
                Err(e) => {
                    log::error!("journal compact failed for {:?}: {e}", self.path);
                    self.new_error = true;
                }
            }
        }
        None
    }

    /// Take the pending write-error flag (reported at most once per failure run).
    pub fn take_new_error(&mut self) -> bool {
        std::mem::take(&mut self.new_error)
    }

    /// Force the OS to flush this journal to disk.
    /// The rewrite counter (see `revision`).
    /// TEST ONLY: perform the rewrite `rewrite_during_sync_for_test` asked
    /// for (as a splice would: the revision moves).
    #[cfg(test)]
    pub(crate) fn test_rewrite_now(&mut self) {
        if std::mem::take(&mut self.rewrite_during_sync_for_test) {
            self.revision += 1;
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// fsync the journal. True only when the bytes up to `absolute_len()`
    /// are on disk now — callers certify durability from this, never from
    /// having merely asked.
    pub fn sync(&mut self) -> bool {
        // C5: a silently failing fsync is indistinguishable from the
        // crash-atomicity bugs compact_crash exists to prevent — log it
        // (once per failure run), but never toast: the append path already
        // owns the user-facing disk-full banner.
        match self.file.sync_data() {
            Ok(()) => {
                self.sync_err_logged = false;
                self.synced = self.base + self.len;
                // R4-F4: clear dirty ONLY on success, like finish_tick_sync.
                // on_exit's dying-tail flush is the caller that matters: a
                // dead terminal appends nothing further, so a cleared-but-
                // unsynced dirty flag would end retries forever and leave the
                // tail page-cache-only.
                self.dirty = false;
                self.last_sync = Instant::now();
                true
            }
            Err(e) => {
                if !self.sync_err_logged {
                    log::warn!("journal fsync failed for {:?}: {e}", self.path);
                    self.sync_err_logged = true;
                }
                self.last_sync = Instant::now();
                false
            }
        }
    }

    /// Power-loss-grade flush policy, first half (flush-tick thread): under
    /// the journal lock, decide due-ness — fsync a dirty journal once its
    /// output burst has ended (idle ≥500ms) or, for sustained output that
    /// never idles, at least every 2s — and hand back a duplicated handle so
    /// the fsync itself runs OUTSIDE the lock (ingest must not wait out a
    /// slow disk's fsync). `dirty` clears now: appends racing the
    /// out-of-lock sync re-mark it, and the journal only appends, so a
    /// handle taken here covers every byte appended up to this point — the
    /// power-loss exposure bound is unchanged. A compaction racing the sync
    /// swaps `self.file`, leaving the dup pointing at the pre-compaction
    /// file — harmless (compact() sync_all'd the replacement before the
    /// rename). Callers pass the result to `finish_tick_sync`.
    #[cfg(test)]
    pub fn begin_tick_sync(&mut self) -> Option<SyncTicket> {
        self.begin_sync(false)
    }

    /// J6: the absolute length the last COMPLETED successful sync covers
    /// (never a sync still in flight).
    pub fn synced_len(&self) -> u64 {
        self.synced
    }

    /// Is anything appended that no fsync covers yet?
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// `begin_tick_sync`, optionally without the burst/age gate (`now`: the
    /// caller needs the bytes durable at once — an exit, a link death).
    ///
    /// K11: `now_please` also starts a sync when nothing is dirty but bytes
    /// are not yet COVERED by a completed sync (another certifier's sync is
    /// still in flight): a shutdown must not certify less than what is on
    /// the file, nor wait on someone else's fsync — it syncs them itself.
    pub fn begin_sync(&mut self, now_please: bool) -> Option<SyncTicket> {
        let covered = self.synced >= self.base + self.len;
        let wanted = self.dirty || (now_please && !covered);
        if !wanted {
            return None;
        }
        let now = Instant::now();
        let burst_ended = now.duration_since(self.last_append) >= std::time::Duration::from_millis(500);
        let aged = now.duration_since(self.last_sync) >= std::time::Duration::from_secs(2);
        if !(now_please || burst_ended || aged) {
            return None;
        }
        #[cfg(test)]
        let clone = if self.fail_clone_for_test { Err(std::io::Error::other("test: no duplicate handle")) } else { self.file.try_clone() };
        #[cfg(not(test))]
        let clone = self.file.try_clone();
        match clone {
            Ok(file) => {
                self.dirty = false;
                self.last_sync = now;
                Some(SyncTicket { file, upto: self.base + self.len, rev: self.revision })
            }
            Err(_) => {
                // Degrade: sync under the lock (the pre-r3 behavior).
                let _ = self.sync();
                None
            }
        }
    }

    /// Second half: record the out-of-lock fsync result. Failure re-marks
    /// dirty (the next tick retries) and keeps the log-once-per-failure-run
    /// discipline `sync()` uses. Takes the io::Result itself (R4-H4) so the
    /// log line can distinguish disk-full from handle-invalid.
    pub fn finish_tick_sync(&mut self, t: &SyncTicket, res: &std::io::Result<()>) {
        match res {
            Ok(()) => {
                self.sync_err_logged = false;
                // J6: only now are these bytes durable (the same revision:
                // a rewrite since covered its own bytes with its own sync).
                if t.rev == self.revision {
                    self.synced = self.synced.max(t.upto);
                }
            }
            Err(e) => {
                self.dirty = true;
                if !self.sync_err_logged {
                    log::warn!("journal fsync failed for {:?}: {e}", self.path);
                    self.sync_err_logged = true;
                }
            }
        }
    }

    /// Keep only the tail, cut at a line boundary so the VT stream restarts
    /// at a clean point.
    fn compact(&mut self) -> anyhow::Result<()> {
        // Read ONLY the tail being kept: this runs on the pty-ingest thread
        // with the journal lock held, and the file is >8MB here — reading
        // all of it doubled both the IO and the transient allocation for
        // bytes that were about to be dropped. `skip` is measured against
        // the file's own length so the kept range is exact even if len
        // drifted. Byte-identical to the old full-read cut: the boundary
        // scan starts at the same absolute position.
        let mut src = File::open(&self.path)?;
        let file_len = src.metadata()?.len();
        let skip = file_len.saturating_sub(COMPACT_KEEP);
        src.seek(SeekFrom::Start(skip))?;
        let mut data = Vec::new();
        src.read_to_end(&mut data)?;
        // Advance to just past the tail's first '\n' (NOT via
        // cut_at_line_boundary — its at==0 early-return means "keep the
        // whole file", which only applies when nothing was skipped). No
        // newline in the tail ⇒ keep it whole, exactly like the old cut.
        let start = if skip == 0 {
            0
        } else {
            data.iter()
                .position(|&b| b == b'\n')
                .map(|p| p + 1)
                .unwrap_or(0)
        };
        let tmp = self.path.with_extension("log.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&data[start..])?;
            // The rename below only swaps the name; the DATA must be durable
            // before the journal name points at it, or a power cut in the next
            // couple of seconds leaves a truncated/empty journal behind an
            // already-committed swap.
            f.sync_all()?;
        }
        // Atomic swap: rename-over the live journal (MoveFileExW/POSIX-rename
        // replaces an existing destination). Never remove_file first — a crash
        // between remove and rename would leave NO journal at all, and .log.tmp
        // is never recovered by open(). Either the rename committed (compacted
        // tail, fsynced above) or it didn't (full pre-compaction journal): the
        // name always resolves to a complete file.
        std::fs::rename(&tmp, &self.path)?;
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.len = self.file.metadata()?.len();
        self.revision += 1;
        // The cut bytes leave the file but not the stream's coordinate space.
        self.base += skip + start as u64;
        // The replacement was sync_all'd before the rename; bytes appended
        // since the last sync (not in it) stay unsynced.
        self.synced = self.synced.min(self.base + self.len);
        Ok(())
    }

    /// Bytes for the absolute-offset range [abs_start, abs_end), clamped to
    /// what the file still holds (compaction may have cut the head) and to
    /// `max` bytes. Returns (bytes, clipped) where clipped = the head was cut
    /// or `max` was hit. Opens a FRESH handle (same pattern as `tail()`): the
    /// append handle's position/mode must never be disturbed under concurrent
    /// appends. Callers hold the journal lock, so `base`/`len` are stable
    /// across the read.
    pub fn read_range(&self, abs_start: u64, abs_end: u64, max: usize) -> (Vec<u8>, bool) {
        let mut clipped = abs_start < self.base;
        let start = abs_start.saturating_sub(self.base).min(self.len);
        let end = abs_end.saturating_sub(self.base).min(self.len);
        if end <= start {
            return (Vec::new(), clipped);
        }
        let mut take = (end - start) as usize;
        if take > max {
            take = max;
            clipped = true;
        }
        let Ok(mut f) = File::open(&self.path) else {
            return (Vec::new(), clipped);
        };
        if f.seek(SeekFrom::Start(start)).is_err() {
            return (Vec::new(), clipped);
        }
        let mut buf = vec![0u8; take];
        let mut filled = 0usize;
        while filled < take {
            match f.read(&mut buf[filled..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => filled += n,
            }
        }
        buf.truncate(filled);
        if filled < take {
            clipped = true; // mid-loop read error: the caller must not
                            // assume the whole requested range was returned
        }
        (buf, clipped)
    }

    /// pw1 attach lock-split: the raw byte delta `[from, absolute_len())`,
    /// or `None` when it is not FULLY reconstructible — the head compacted
    /// past `from` between the caller's two lock holds, or a persistent
    /// read error — in which case the caller must fall back to
    /// re-serializing under the lock (a partial delta with a StreamPos at
    /// absolute_len would be a silent stream gap: worse than the ~20ms the
    /// split saves). Loop-drains `read_range`'s `max` clip so a flood-sized
    /// delta can never be silently truncated; callers hold the journal
    /// lock, so `base`/`len` are frozen and the loop terminates.
    pub fn delta_from(&self, from: u64) -> Option<Vec<u8>> {
        // Head-cut check FIRST: read_range clamps a pre-base start onto the
        // file head and returns bytes that do NOT begin at `from` — those
        // must never be appended after a serialization taken at `from`.
        if from < self.base {
            return None;
        }
        let end = self.absolute_len();
        // Per-read cap only (the loop re-reads until `end`): bounds each
        // transient buffer, not the delta.
        const CHUNK: usize = 1024 * 1024;
        let mut out = Vec::new();
        let mut at = from;
        while at < end {
            let (bytes, _clipped) = self.read_range(at, end, CHUNK);
            if bytes.is_empty() {
                // Open/seek/read failure: the remainder is unreadable and a
                // gapped delta must never be emitted.
                return None;
            }
            // A short (mid-loop-error) read is safe to keep: the next
            // iteration re-reads from the exact continuation offset, so the
            // output is contiguous or the loop bails above.
            at += bytes.len() as u64;
            out.extend_from_slice(&bytes);
        }
        Some(out)
    }

    /// remote-persistence SPLICE: replace the absolute range `[cut, from)`
    /// with `insert`, keeping everything after `from`. The reattach rule:
    /// `cut` is the end of the last holder mark this journal made durable,
    /// `from` is just past the new connection's `hattach`, `insert` is the
    /// local screen erase — so the journal reads `kept history + erase +
    /// the holder's image + live`, with nothing lost and nothing twice.
    ///
    /// J9: TRANSACTIONAL. The new journal (the kept bytes, `insert`, the
    /// tail after `from`) is written to a file of its own and fsynced; only
    /// then does an atomic rename put it in place, the very handle it was
    /// written through becoming the journal's append handle (no reopen that
    /// could fail after the swap). Any failure before the rename leaves the
    /// journal EXACTLY as received — file, length, revision, sync state — so
    /// the caller's "keep the journal as received" is the truth and nothing
    /// that describes it (blocks, preface, clients) needs reconciling. A
    /// power cut leaves either journal, whole. Returns the new absolute
    /// offset of the byte that was at `from`.
    pub fn splice(&mut self, cut: u64, from: u64, insert: &[u8]) -> std::io::Result<u64> {
        let end = self.absolute_len();
        if cut < self.base || cut > from || from > end {
            return Err(std::io::Error::other(format!(
                "splice out of range (base {} cut {cut} from {from} end {end})",
                self.base
            )));
        }
        let tail = if from < end {
            self.delta_from(from)
                .ok_or_else(|| std::io::Error::other("splice tail unreadable"))?
        } else {
            Vec::new()
        };
        let keep = cut - self.base;
        let tmp = splice_temp_path(&self.path);
        let built = (|| -> std::io::Result<(File, u64)> {
            // K9: an APPEND handle (as `open_path`'s): it becomes the
            // journal's own, positioned by the mode — nothing to seek after
            // the swap.
            let mut out = OpenOptions::new().create_new(true).append(true).read(true).open(&tmp)?;
            let mut src = File::open(&self.path)?;
            let copied = std::io::copy(&mut (&mut src).take(keep), &mut out)?;
            if copied != keep {
                return Err(std::io::Error::other("splice: the kept bytes could not be read back"));
            }
            #[cfg(test)]
            if self.fail_splice_for_test == 1 {
                return Err(std::io::Error::other("injected failure after the kept bytes were copied"));
            }
            #[cfg(test)]
            if self.fail_splice_for_test == 2 {
                out.write_all(&insert[..insert.len() / 2])?;
                return Err(std::io::Error::other("injected failure after a partial write"));
            }
            out.write_all(insert)?;
            out.write_all(&tail)?;
            out.sync_all()?;
            let len = keep + insert.len() as u64 + tail.len() as u64;
            Ok((out, len))
        })();
        let (out, new_len) = match built {
            Ok(b) => b,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        // The swap: the only step that changes the journal.
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            drop(out);
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        // `out` now names the journal; it becomes the append handle. K9:
        // nothing after the swap can fail — the in-memory state follows it
        // unconditionally.
        self.file = out;
        self.len = new_len;
        // Offsets after `cut` moved: a watermark of the old revision never
        // certifies the new bytes.
        self.revision += 1;
        self.dirty = false;
        self.synced = self.base + self.len;
        self.last_append = Instant::now();
        self.last_sync = Instant::now();
        Ok(cut + insert.len() as u64)
    }


    /// The replay-sized tail ENDING at absolute offset `upto` (the splice
    /// rebuilds the preface from the kept history only), cut to a line
    /// boundary when it starts mid-file.
    pub fn tail_upto(&self, upto: u64) -> Vec<u8> {
        let start = upto.saturating_sub(REPLAY_MAX).max(self.base);
        let (mut data, _) = self.read_range(start, upto, REPLAY_MAX as usize);
        if start > self.base {
            drop_partial_first_line(&mut data);
        }
        data
    }

    /// The replay tail for a newly attached client.
    pub fn tail(&self) -> Vec<u8> {
        let mut f = match File::open(&self.path) {
            Ok(f) => f,
            Err(_) => return Vec::new(),
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let from = len.saturating_sub(REPLAY_MAX);
        if f.seek(SeekFrom::Start(from)).is_err() {
            return Vec::new();
        }
        let mut data = Vec::new();
        if f.read_to_end(&mut data).is_err() {
            return Vec::new();
        }
        if from > 0 {
            // `from` is a fixed byte offset — essentially always mid-line
            // (often mid-escape). Drop the partial first line so the replay
            // parser starts at a clean point, exactly like compact()'s scan
            // (r2-F3: the old cut_at_line_boundary(&data, 0) early-returned
            // 0 unconditionally, so nothing was ever dropped).
            drop_partial_first_line(&mut data);
        }
        data
    }

    pub fn delete(id: Uuid) {
        let path = journal_path(id);
        let _ = std::fs::remove_file(&path);
        // K9: and a splice's leftover build of it (a crash mid-splice).
        let prefix = format!("{id}.log.");
        if let Ok(rd) = std::fs::read_dir(journals_dir()) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(&prefix) && n.ends_with(".tmp") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

/// Advance past the first '\n' (keep everything when there is none — one
/// giant line beats an empty replay). Only call when the buffer is known to
/// start mid-line.
fn drop_partial_first_line(data: &mut Vec<u8>) {
    let cut = data
        .iter()
        .position(|&b| b == b'\n')
        .map(|p| p + 1)
        .unwrap_or(0);
    data.drain(..cut);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// R4-T4: the begin_tick_sync / finish_tick_sync dirty discipline. A
    /// forgotten re-mark on failure silently voids the ≤600ms power-loss
    /// bound — the retry guarantee is the whole point of the two-phase shape.
    #[test]
    fn tick_sync_dirty_discipline() {
        let dir = std::env::temp_dir().join(format!("tc-journal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut j = Journal::open_path(dir.join("t.log"), 0).unwrap();

        // Clean journal ⇒ nothing due.
        assert!(j.begin_tick_sync().is_none(), "clean journal must not sync");

        // Append marks dirty, but a mid-burst journal is not due yet.
        j.append(b"hello");
        assert!(j.dirty);
        assert!(j.begin_tick_sync().is_none(), "mid-burst (<500ms idle) not due");

        // Sustained output that never idles is still due at the 2s cap.
        j.last_sync = Instant::now() - Duration::from_secs(3);
        let t = j.begin_tick_sync().expect("aged journal is due");
        assert!(!j.dirty, "dirty clears at begin (racing appends re-mark it)");

        // Failure RE-MARKS dirty — the retry guarantee — and logs once.
        j.dirty = false;
        j.finish_tick_sync(&t, &Err(std::io::Error::other("synthetic")));
        assert!(j.dirty, "failed fsync must re-mark dirty");
        assert!(j.sync_err_logged);

        // Next tick retries (burst over) and success resets the log-once run.
        j.last_append = Instant::now() - Duration::from_millis(600);
        let t = j.begin_tick_sync().expect("burst-ended dirty journal is due");
        let res = t.file.sync_data();
        assert!(res.is_ok());
        j.finish_tick_sync(&t, &res);
        assert!(!j.dirty);
        assert!(!j.sync_err_logged, "success resets the log-once discipline");

        // R4-F4 sibling: sync() clears dirty on its Ok arm.
        j.append(b"tail");
        assert!(j.dirty);
        j.sync();
        assert!(!j.dirty, "successful sync() clears dirty");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// pw1 attach lock-split: `delta_from` must loop-drain `read_range`'s
    /// per-read `max` clip — a delta larger than one read's cap must come
    /// back COMPLETE (a truncated delta with a StreamPos at absolute_len
    /// would be a silent stream gap). Also pins the exact-bytes and
    /// empty-delta contracts.
    #[test]
    fn delta_from_loop_drains_past_the_read_cap() {
        let dir = std::env::temp_dir().join(format!("tc-journal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut j = Journal::open_path(dir.join("t.log"), 0).unwrap();

        j.append(b"prefix before the attach snapshot\r\n");
        let off0 = j.absolute_len();

        // Empty delta (no bytes between the holds): Some(empty), never None.
        assert_eq!(j.delta_from(off0).as_deref(), Some(&[][..]));

        // A 2.5MiB flood lands between hold 1 and hold 2 — larger than the
        // 1MiB per-read cap, so a non-looping read would truncate it.
        let mut flood = Vec::with_capacity(2_621_440);
        let mut i = 0u64;
        while flood.len() < 2_621_440 {
            flood.extend_from_slice(format!("\x1b[31mrow {i:08}\x1b[0m data\r\n").as_bytes());
            i += 1;
        }
        j.append(&flood);
        let delta = j.delta_from(off0).expect("in-file range must reconstruct");
        assert_eq!(delta.len(), flood.len(), "delta must not clip at the read cap");
        assert_eq!(delta, flood, "delta must be the exact appended bytes");

        // Mid-range start reconstructs exactly too.
        let mid = off0 + 1_500_000;
        let d2 = j.delta_from(mid).expect("mid-range delta");
        assert_eq!(d2, flood[1_500_000..], "delta from a mid offset is exact");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// pw1 attach lock-split: a compaction between the two lock holds can
    /// cut the head past the hold-1 offset — `delta_from` must then refuse
    /// (None ⇒ the caller re-serializes under the lock) rather than return
    /// bytes that begin at the post-cut head (read_range's clamp) and gap
    /// the stream.
    #[test]
    fn delta_from_refuses_a_compacted_head() {
        let dir = std::env::temp_dir().join(format!("tc-journal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut j = Journal::open_path(dir.join("t.log"), 0).unwrap();

        j.append(b"the hold-1 snapshot point is in this early region\r\n");
        let off0 = j.absolute_len();
        // Blow past MAX_LEN so append() compacts and the head moves.
        let row = vec![b'x'; 64 * 1024];
        let mut compacted = false;
        for _ in 0..((MAX_LEN / (64 * 1024)) + 4) {
            if j.append(&row).is_some() {
                compacted = true;
                break;
            }
        }
        assert!(compacted, "test setup: compaction must have run");
        assert!(off0 < j.base, "test setup: the head must have moved past off0");
        assert_eq!(
            j.delta_from(off0),
            None,
            "a pre-base start must refuse — clamped bytes would gap the stream"
        );
        // A post-compaction offset still works.
        let off1 = j.absolute_len();
        j.append(b"fresh bytes");
        assert_eq!(j.delta_from(off1).as_deref(), Some(&b"fresh bytes"[..]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// remote-persistence INVARIANT 3 (local half): the splice keeps the
    /// journal up to the durable mark, drops everything after it — the bytes
    /// a dying link delivered past the mark AND the reconnect's login noise
    /// — and continues with the image. Simulated power cut: the journal
    /// holds garbage past the checkpoint (a half-flushed page), which must
    /// never survive into the result.
    #[test]
    fn a_splice_temp_is_a_sweepable_per_process_name() {
        let p = std::env::temp_dir().join(format!("{}.log", Uuid::new_v4()));
        let t = splice_temp_path(&p);
        let name = t.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(crate::daemon::privfile::temp_writer_pid(&name), Some(std::process::id()), "{name}");
        assert!(name.starts_with(&*p.file_name().unwrap().to_string_lossy()));
    }

    /// K9: deleting a journal removes a crash-leftover splice build too.
    #[test]
    fn a_deleted_journal_leaves_no_splice_build() {
        crate::daemon::lockorder_tests::test_data_dir();
        let id = Uuid::new_v4();
        std::fs::create_dir_all(journals_dir()).unwrap();
        let leftover = journals_dir().join(format!("{id}.log.999999.3.tmp"));
        std::fs::write(journal_path(id), b"x").unwrap();
        std::fs::write(&leftover, b"y").unwrap();
        Journal::delete(id);
        assert!(!journal_path(id).exists() && !leftover.exists(), "the journal and its splice leftover are gone");
    }

    /// K9: after a successful splice the in-memory state and the file agree
    /// at once, and the handle appends after the new bytes.
    #[test]
    fn a_spliced_journal_appends_after_its_new_bytes() {
        let path = std::env::temp_dir().join(format!("{}.log", Uuid::new_v4()));
        let mut j = Journal::open_path(path.clone(), 0).unwrap();
        let _ = j.append(b"ABCDEFGHIJ");
        let end = j.absolute_len();
        j.splice(5, end, b"--").expect("splice");
        assert_eq!(j.absolute_len(), std::fs::metadata(&path).unwrap().len(), "memory and file agree after the swap");
        let _ = j.append(b"Z");
        assert_eq!(std::fs::read(&path).unwrap(), b"ABCDE--Z", "appended after the spliced bytes");
        drop(j);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn splice_replaces_the_range_after_the_durable_mark() {
        let dir = std::env::temp_dir().join(format!("tc-journal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut j = Journal::open_path(dir.join("t.log"), 1000).unwrap();
        j.append(b"line 1\r\nline 2\r\n\x1b]7717;h;hmark;7b226d223a317d\x07");
        let mark_end = j.absolute_len();
        j.append(b"line 3\r\nli\x00\x00\x00garbage-after-power-cut");
        j.append(b"\r\n\x1b[8mSEAM\x1b[28m\r\n\r\n\x1b[H"); // the relaunch seam
        j.append(b"ssh login noise ");
        let hattach = b"\x1b]7717;h2;hattach;7b7d\x07";
        let before_hattach = j.absolute_len();
        j.append(hattach);
        let from = before_hattach + hattach.len() as u64;
        j.append(b"IMAGE: line 3\r\nline 4\r\n");
        let rev0 = j.revision();
        let at = j.splice(mark_end, from, b"\x1b[H\x1b[J").unwrap();
        assert_eq!(at, mark_end + 6);
        // A rewrite voids every durability watermark taken before it.
        assert!(j.revision() > rev0, "a splice bumps the journal revision");
        let all = j.delta_from(1000).unwrap();
        assert_eq!(
            all,
            b"line 1\r\nline 2\r\n\x1b]7717;h;hmark;7b226d223a317d\x07\x1b[H\x1b[JIMAGE: line 3\r\nline 4\r\n"
        );
        assert_eq!(j.absolute_len(), 1000 + all.len() as u64);
        // The file itself (a fresh open = a restart) agrees.
        drop(j);
        let j2 = Journal::open_path(dir.join("t.log"), 1000).unwrap();
        assert_eq!(j2.delta_from(1000).unwrap(), all);
        // Out-of-range splices are refused, never applied.
        let mut j3 = Journal::open_path(dir.join("t.log"), 1000).unwrap();
        assert!(j3.splice(10, 20, b"").is_err(), "cut before the compaction base");
        let end = j3.absolute_len();
        assert!(j3.splice(end, end + 1, b"").is_err(), "from beyond the end");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// r2-F3: a >REPLAY_MAX journal's replay tail must start on a line
    /// boundary — the fixed-offset cut lands mid-line/mid-escape otherwise.
    #[test]
    fn tail_cut_drops_the_partial_first_line() {
        let mut d = b"\x1b[31mtruncated escape tail\r\nclean line\r\n".to_vec();
        drop_partial_first_line(&mut d);
        assert_eq!(d, b"clean line\r\n");
        // No newline at all: keep everything.
        let mut d = b"one giant line with no newline".to_vec();
        drop_partial_first_line(&mut d);
        assert_eq!(d, b"one giant line with no newline");
        // Newline-first: drops just that empty head.
        let mut d = b"\nrest".to_vec();
        drop_partial_first_line(&mut d);
        assert_eq!(d, b"rest");
    }
}
