#!/usr/bin/env python3
"""pulse-hold end-to-end harness (Linux side; CI runs it against an sshd
container, locally it runs inside a disposable rig).

`Local` emulates what the local Pulse daemon does for one persistent ssh
terminal: it runs `ssh -tt … pulse-hold attach …`, answers `hauth` with the
session secret, journals every byte, tracks the last holder mark it
journaled, and on reattach passes `--since <inst>:<mark>` and SPLICES its
journal exactly like the daemon: journal[:mark_end] + (leave alt if the kept
stream is in it) + ESC[H ESC[J + everything after the new `hattach`.

Environment:
  SSH_ARGS   ssh flags + destination for the test user (passwordless sudo)
  HOLD_BIN   local path of the pulse-hold binary to upload and run
  AS_USER    command prefix that runs a shell command as another local user
             on the TARGET, with {user} substituted (optional; S6 skips
             without it), e.g. "docker exec -u {user} rig sh -c"
  HOLD_BIN_NEXT  a build with the NEXT wire protocol (cargo feature
             test-proto-next) for S9; required for S9
Scenarios: python3 harness.py [s1 s2 ...]   (no names: every scenario in SCEN)
           python3 harness.py --shard k/n  (CI: shard k of n, see SHARD_OF)
"""
import hashlib, json, os, re, secrets, shlex, socket, subprocess, sys, threading, time

SSH_ARGS = shlex.split(os.environ.get("SSH_ARGS", ""))
HOLD_BIN = os.environ["HOLD_BIN"]
AS_USER = os.environ.get("AS_USER", "")
SHA = hashlib.sha256(open(HOLD_BIN, "rb").read()).hexdigest()
H12 = SHA[:12]
BIN = f"$HOME/.pulse/rt/{H12}/pulse-hold"
TOK = "abcd"
FAILS = []
HOLD_BIN_NEXT = os.environ.get("HOLD_BIN_NEXT", "")


def log(*a):
    print(time.strftime("%H:%M:%S ") + " ".join(str(x) for x in a), flush=True)


def check(cond, what):
    log(("PASS " if cond else "FAIL ") + what)
    if not cond:
        FAILS.append(what)


CLEANUPS = []


def on_cleanup(cmd):
    """R11 (A5, Astra): register a remote restoration for the running
    scenario; the runner executes it after the scenario WHATEVER happened
    (a check failing, an exception) — not only when everything before it
    succeeded."""
    CLEANUPS.append(lambda: rsh(cmd))


def on_cleanup_fn(f):
    CLEANUPS.append(f)


def run_cleanups():
    while CLEANUPS:
        f = CLEANUPS.pop()
        try:
            f()
        except Exception as e:  # noqa: BLE001
            check(False, f"cleanup raised {type(e).__name__}: {e}")


def rig_intact(after):
    """After every scenario: the default build every later scenario execs is
    there, runnable, and not left back-dated (a back-dated default build is
    what a later gc collects — round 8's s15–s22 `hattach` timeouts)."""
    out = rsh(f"test -x {BIN} && echo PRESENT; echo AGE=$(( $(date +%s) - $(stat -c %Y {BIN} 2>/dev/null || echo 0) ))")
    m = re.search(r"AGE=(-?\d+)", out)
    age = int(m.group(1)) if m else 1 << 40
    check("PRESENT" in out and age < 30 * 86400, f"rig intact after {after}: the default build present and not back-dated ({out.strip()!r})")


def fault(name):
    """TEST OF THE HARNESS ONLY (R11, A5): a fixture fault injected by name
    through HARNESS_FAULT — proves a scenario reports (rather than masks) a
    failed setup, and restores the rig even when it raises."""
    return name in os.environ.get("HARNESS_FAULT", "").split(",")


def unhex(h):
    return json.loads(bytes.fromhex(h.decode()).decode())


def rsh(cmd, stdin=None, timeout=60):
    """Run a command on the target as the test user (sh -c, any login shell)."""
    r = subprocess.run(["ssh", "-o", "BatchMode=yes", *SSH_ARGS, "sh -c " + shlex.quote(cmd)],
                       input=stdin, capture_output=True, timeout=timeout)
    return (r.stdout + r.stderr).decode(errors="replace")


def rsh_ok(cmd, stdin=None, timeout=60):
    """N11: `rsh` for a fixture's SETUP — its exit status must be 0 and its
    stderr empty, or the scenario fails here (R8: a failed `cp` let later
    substring checks pass on error text)."""
    r = subprocess.run(["ssh", "-o", "BatchMode=yes", *SSH_ARGS, "sh -c " + shlex.quote(cmd)],
                       input=stdin, capture_output=True, timeout=timeout)
    out, err = r.stdout.decode(errors="replace"), r.stderr.decode(errors="replace")
    if r.returncode != 0 or err.strip():
        raise RuntimeError(f"fixture setup failed (rc {r.returncode}): {err.strip()[-300:]!r} — {cmd[:160]!r}")
    return out


def local_argv():
    """Every command line on THIS machine (where the harness and Pulse's ssh
    client run). Its own children are always readable; another account's
    process whose cmdline cannot be read is skipped."""
    out = []
    for p in os.listdir("/proc"):
        if p.isdigit():
            try:
                with open(f"/proc/{p}/cmdline", "rb") as f:
                    out.append(f.read().replace(b"\0", b" ").decode(errors="replace"))
            except OSError:
                pass
    return "\n".join(out)


def as_user(user, cmd):
    if not AS_USER:
        return None
    pre = shlex.split(AS_USER.replace("{user}", user))
    r = subprocess.run(pre + [cmd], capture_output=True, timeout=60)
    return (r.stdout + r.stderr).decode(errors="replace")


def upload():
    data = open(HOLD_BIN, "rb").read()
    # R11 (A1): installed the way Pulse's uploads now do it — the uploaded
    # binary publishes ITSELF (`publish`, under the publish lock gc honours).
    cmd = (f"umask 077; d=$HOME/.pulse/rt/{H12}; mkdir -p $HOME/.pulse $d && chmod 700 $HOME/.pulse && "
           f"cat > $d/.up.harness$$ && chmod 700 $d/.up.harness$$ && "
           f"$d/.up.harness$$ self-check {SHA} && $d/.up.harness$$ publish $d && test -x $d/pulse-hold")
    t0 = time.time()
    out = rsh(cmd, stdin=data)
    check(out.startswith("ok "), f"upload + self-check ({len(data)} B, {time.time()-t0:.2f}s): {out.strip()}")


def mark_re(tok):
    return re.compile(rb"\x1b\]7717;" + tok.encode() + rb";hmark;([0-9a-f]+)\x07")


def att_re(tok):
    return re.compile(rb"\x1b\]7717;" + tok.encode() + rb";hattach;([0-9a-f]+)\x07")


# R11 (A3): what follows Pulse's inert secret line (`verbs::SECRET_INERT_TRAILER`):
# its ^U, then the second, harmless kill (x, ^E, ^U).
SECRET_TRAILER = b"\x15x\x05\x15"
AUTH_RE = re.compile(rb"\x1b\]7717;([0-9a-z]+);hauth;[0-9a-f]*\x07")
ALT_RE = re.compile(rb"\x1b\[\?(?:[0-9;]*;)?(?:47|1047|1049)(?:;[0-9;]*)?([hl])")


def ends_in_alt(b):
    m = list(ALT_RE.finditer(b))
    return bool(m) and m[-1].group(1) == b"h"


class Local:
    def __init__(self, sid):
        self.sid = sid
        self.secret = secrets.token_bytes(32)
        self.base = bytearray()
        self.after = bytearray()
        self.stream = bytearray()
        self.cut = False
        self.lock = threading.Lock()
        self.proc = None
        self.info = None
        self.inst = None
        self.n = 0
        self.tok = TOK
        self.nonce = ""
        self.answer_dsr = False
        self.extra = ""
        self.err = bytearray()
        self.cmd = "bash -l"
        # R11 (A3): False — this Local plays a Pulse that has not answered
        # (yet): the scenario types the credential or the refusal itself.
        self.answer_auth = True
        # Bytes typed into the terminal right away, before the attach
        # client has even asked for the secret (B2).
        self.typeahead = b""
        # R12 (A1): False — an ATTACH-ONLY client (no `--create`), as a
        # typed promotion that may only reattach.
        self.create = True

    def journal(self):
        with self.lock:
            return bytes(self.base) + (bytes(self.after) if self.cut else b"")

    def last_mark(self):
        j = self.journal()
        ms = list(mark_re(self.tok).finditer(j))
        if not ms:
            return None, None
        m = ms[-1]
        return unhex(m.group(1))["m"], m.end()

    def connect(self, since=True, size="120x35", secret=None, bin_=BIN, expect=True):
        self.n += 1
        prev_tok = self.tok
        # The REAL token (hex) rides the secret line; the command line only
        # carries a one-shot nonce — exactly as Pulse does.
        self.tok = f"{TOK}{self.n:04x}{secrets.token_hex(4)}"
        self.nonce = f"feed{self.n:04x}{secrets.token_hex(4)}"
        args = f"--id {self.sid}{' --create' if self.create else ''} --size {size}{self.extra}"
        mid = None
        if since and self.proc is not None and self.inst:
            j = self.journal()
            ms = list(mark_re(prev_tok).finditer(j))
            if ms:
                m = ms[-1]
                mid = unhex(m.group(1))["m"]
                kept = j[:m.end()]
                self.base = bytearray(kept)
                self.kept_alt = ends_in_alt(kept)
                args += f" --since {self.inst}:{mid}"
            else:
                self.base = bytearray(j)
                self.kept_alt = ends_in_alt(j)
        else:
            self.base = bytearray()
            self.kept_alt = False
        self.after = bytearray()
        self.stream = bytearray()
        self.cut = False
        self.info = None
        self.use_secret = secret or self.secret
        agent = f"SSH_AUTH_SOCK={self.agent} " if getattr(self, "agent", None) else ""
        agent += getattr(self, "env", "")
        cmd = f"{agent}PULSE_HTOK={self.nonce} TERM=xterm-256color exec {bin_} attach {args} -- {self.cmd}"
        log(f"[{self.sid}] connect since={mid} size={size}")
        self.proc = subprocess.Popen(["ssh", "-tt", "-o", "BatchMode=yes", *SSH_ARGS, cmd],
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.PIPE, bufsize=0)
        if self.typeahead:
            self.proc.stdin.write(self.typeahead)
            self.proc.stdin.flush()
        self.t0 = time.time()
        self.pumps = [threading.Thread(target=self._pump, args=(self.proc,), daemon=True),
                      threading.Thread(target=self._errpump, args=(self.proc,), daemon=True)]
        for t in self.pumps:
            t.start()
        if expect:
            self.wait(lambda: self.cut, 20, "hattach", proc_must_live=True)
            log(f"[{self.sid}] hattach {self.info} after {time.time()-self.t0:.2f}s")
            self.inst = self.info.get("inst")
        return mid

    def _errpump(self, proc):
        while True:
            b = proc.stderr.read1(4096) if hasattr(proc.stderr, "read1") else proc.stderr.read(4096)
            if not b:
                break
            self.err += b

    def _pump(self, proc):
        fd = proc.stdout
        answered = False
        while True:
            b = fd.read1(65536) if hasattr(fd, "read1") else fd.read(65536)
            if not b:
                break
            with self.lock:
                if proc is not self.proc:
                    break
                self.stream += b
                if not answered and self.answer_auth and AUTH_RE.search(self.stream):
                    answered = True
                    # R11 (A3): Pulse's form — the inert line plus the
                    # second, harmless kill (`^U x ^U`), in one write.
                    proc.stdin.write(b"PULSE-SECRET:" + self.use_secret.hex().encode() + b":" + self.tok.encode() + SECRET_TRAILER)
                    proc.stdin.flush()
                if not self.cut:
                    m = att_re(self.tok).search(self.stream)
                    if m:
                        self.info = unhex(m.group(1))
                        self.cut = True
                        tail = bytes(self.stream[m.end():])
                        if not self.info.get("created") and len(self.base):
                            # The local clear at the splice point (a fresh
                            # ConPTY swallows the holder's in-band one).
                            self.after = bytearray((b"\x1b[?1049l" if self.kept_alt else b"") + b"\x1b[H\x1b[J" + tail)
                        else:
                            self.after = bytearray(tail)
                else:
                    self.after += b
                # The local terminal answers cursor-position queries while
                # attached (exactly what the Pulse daemon's Term does).
                if self.cut and self.answer_dsr:
                    for _ in range(b.count(b"\x1b[6n")):
                        proc.stdin.write(b"\x1b[5;7R")
                        proc.stdin.flush()
        self.rc = proc.wait()

    def send(self, s):
        self.proc.stdin.write(s.encode() if isinstance(s, str) else s)
        self.proc.stdin.flush()

    def text(self):
        return re.sub(rb"\x1b\][^\x07]*\x07|\x1b\[[0-9;?]*[ -/]*[@-~]|\r", b"", self.journal()).decode(errors="replace")

    def wait(self, pred, timeout, what, proc_must_live=False):
        t = time.time()
        while time.time() - t < timeout:
            if pred():
                return True
            # N11: a client that exited is said at once, with what it said
            # (R8: a missing binary timed out 20 s as "hattach"). R10 (Astra):
            # both output pumps are DRAINED first (the exit can be seen before
            # the last bytes are read, and the verdict re-judged on them), and
            # both streams are quoted (ssh -tt puts the remote diagnostic on
            # the pty, i.e. stdout).
            if proc_must_live and self.proc is not None and self.proc.poll() is not None and not pred():
                # R11 (A5, Astra): ONE bounded deadline for both pumps, and
                # whether each reached EOF is established, not assumed: an
                # undrained pump is said in the diagnostic (its last bytes
                # may be missing), never silently judged on.
                undrained = self.drain_pumps(5)
                if pred():
                    return True
                err = bytes(getattr(self, "err", b"")).decode(errors="replace")
                out = bytes(self.stream).decode(errors="replace")
                note = f" (NOT drained after 5 s: {', '.join(undrained)} — output may be incomplete)" if undrained else ""
                raise RuntimeError(f"{what}: the client exited ({self.proc.returncode}){note} — stderr {err.strip()[-300:]!r} stdout {out.strip()[-300:]!r}")
            time.sleep(0.05)
        raise TimeoutError(what)

    def drain_pumps(self, secs):
        """Join both output pumps within ONE overall deadline; the names of
        those that did not reach EOF (an empty list: both drained)."""
        end = time.time() + secs
        for t in getattr(self, "pumps", []):
            t.join(max(0.0, end - time.time()))
        names = ["stdout", "stderr"]
        return [names[i] for i, t in enumerate(getattr(self, "pumps", [])) if t.is_alive()]

    def wait_text(self, s, timeout=20):
        return self.wait(lambda: s in self.text(), timeout, s)

    def kill(self):
        self.proc.kill()
        self.proc.wait()

    def screen(self):
        r = subprocess.run(["ssh", "-o", "BatchMode=yes", *SSH_ARGS,
                            "sh -c " + shlex.quote(f"{BIN} screen --id {self.sid}")],
                           input=(self.secret.hex() + "\n").encode(), capture_output=True, timeout=30)
        return r.stdout.decode(errors="replace")


def render(data, cols, rows, screen=False):
    p = f"/tmp/harness-render-{os.getpid()}.bin"
    open(p, "wb").write(data)
    r = subprocess.run([HOLD_BIN, "render", p, str(cols), str(rows)] + (["--screen"] if screen else []),
                       capture_output=True)
    return r.stdout.decode(errors="replace")


def lines_check(text, n, prefix="line"):
    nums = [int(x) for x in re.findall(rf"^{prefix} (\d+)$", text, re.M)]
    return len(nums), len(nums) - len(set(nums)), len(set(range(1, n + 1)) - set(nums)), nums == sorted(nums)


class Relay:
    """TCP relay that can FREEZE (both sockets stay open, nothing moves): what
    sshd sees when a PC loses power."""

    def __init__(self, target):
        self.frozen = threading.Event()
        self.ls = socket.socket()
        self.ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.ls.bind(("127.0.0.1", 0))
        self.port = self.ls.getsockname()[1]
        self.ls.listen(4)
        self.target = target
        self.keep = []
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            c, _ = self.ls.accept()
            u = socket.create_connection(self.target)
            self.keep += [c, u]
            for a, b in ((c, u), (u, c)):
                threading.Thread(target=self._pipe, args=(a, b), daemon=True).start()

    def _pipe(self, a, b):
        while True:
            if self.frozen.is_set():
                time.sleep(0.2)
                continue
            try:
                d = a.recv(65536)
            except OSError:
                return
            if not d or self.frozen.is_set():
                return
            try:
                b.sendall(d)
            except OSError:
                return


def target_hostport():
    """(host, port) of the target sshd from SSH_ARGS (-p PORT user@host)."""
    port = 22
    host = SSH_ARGS[-1].split("@")[-1]
    for i, a in enumerate(SSH_ARGS):
        if a == "-p":
            port = int(SSH_ARGS[i + 1])
    return host, port


def s1_seam():
    """sudo su + long loop, client killed mid-stream, reattach --since: every
    line exactly once, same root shell."""
    L = Local("a0000000-0000-0000-0000-000000000001")
    L.connect()
    L.wait_text("$ ")
    L.send("sudo su\r")
    L.wait_text("# ")
    L.send("echo ROOTPID=$$ ME=$(whoami)\r")
    L.wait_text("ME=root")
    rootpid = re.search(r"ROOTPID=(\d+) ME=root", L.text()).group(1)
    # Every command line on the HOST (where the holder and the attach client
    # run) and on this machine (where the ssh client that carries the
    # nonce runs: the same machine as the host on a local rig, the CI
    # runner outside the rig's container in CI). The token is on none; the
    # nonce rides the ssh client's command line; and the host scan really
    # read the attach client's own command line (witness — a scan that
    # could read nothing would otherwise "find no token").
    argv = rsh("cat /proc/[0-9]*/cmdline 2>/dev/null | tr '\\0' ' '")
    here = local_argv()
    check(L.tok not in argv and L.tok not in here and L.nonce in here and f"attach --id {L.sid}" in argv,
          f"S1 the verb token is on no argv (only the hauth nonce is): host scan read the attach client {f'attach --id {L.sid}' in argv}, "
          f"nonce on the client's argv {L.nonce in here}, token absent {L.tok not in argv and L.tok not in here}")
    N = 3000
    L.send(f"for i in $(seq 1 {N}); do echo \"line $i\"; sleep 0.004; done; echo LOOP; echo DONE\r")
    time.sleep(4)
    L.kill()
    log("[s1] client killed; detached 8s")
    time.sleep(8)
    L.connect()
    L.wait(lambda: "\nLOOP\nDONE" in L.text(), 120, "loop done")
    time.sleep(0.5)
    txt = render(L.journal(), 120, 35)
    cnt, dup, miss, ordered = lines_check(txt, N)
    check(cnt == N and dup == 0 and miss == 0 and ordered, f"S1 spliced journal: {cnt} lines, dups={dup}, missing={miss}, ordered={ordered}")
    check(render(L.journal(), 120, 35, True).rstrip() == L.screen().rstrip(), "S1 local screen == holder mirror")
    L.send("echo STILL=$$\r")
    L.wait_text("STILL=")
    check(f"STILL={rootpid}" in L.text(), f"S1 same root shell after reattach (pid {rootpid})")
    L.send("exit\r")
    time.sleep(0.3)
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s2_tui_powerloss():
    """Full-screen TUI under sudo su; power-loss (relay frozen, client killed,
    sshd keeps a silent live TCP); reattach at a different size."""
    relay = Relay(target_hostport())
    global SSH_ARGS
    saved = SSH_ARGS
    SSH_ARGS = [a for a in saved]
    host = SSH_ARGS[-1]
    for i, a in enumerate(SSH_ARGS):
        if a == "-p":
            SSH_ARGS[i + 1] = str(relay.port)
    if "-p" not in SSH_ARGS:
        SSH_ARGS = ["-p", str(relay.port)] + SSH_ARGS
    SSH_ARGS[-1] = host.split("@")[0] + "@127.0.0.1" if "@" in host else "127.0.0.1"
    L = Local("a0000000-0000-0000-0000-000000000002")
    try:
        L.connect()
    finally:
        SSH_ARGS = saved
    L.wait_text("$ ")
    L.send("sudo su\r")
    L.wait_text("# ")
    anim = ("printf '\\033[?1049h\\033[?25l'; n=0; while :; do [ -e /tmp/anim.pause ] && { sleep 0.1; continue; }; n=$((n+1)); "
            "for r in $(seq 1 20); do printf '\\033[%d;%dHrow %02d frame %06d\\033[K' $r $((r*2)) $r $n; done; "
            "printf '\\033[24;1Huser %s frames %s\\033[K' $(whoami) $n; echo $n > /tmp/anim.frame; sleep 0.2; done")
    rsh(f"cat > /tmp/anim.sh <<'EOF'\n{anim}\nEOF")
    L.send("bash /tmp/anim.sh\r")
    L.wait_text("frames 5")
    f0 = int(rsh("cat /tmp/anim.frame").strip() or 0)
    relay.frozen.set()
    L.kill()
    log("[s2] power loss simulated (relay frozen, client killed); 20s away")
    time.sleep(20)
    f1 = int(rsh("cat /tmp/anim.frame").strip() or 0)
    check(f1 > f0 + 20, f"S2 TUI kept running while detached (frame {f0} -> {f1})")
    # Freeze the TUI BEFORE reattaching: the comparison is then of the
    # reattach IMAGE itself, not of live repaints that followed it.
    rsh("sudo touch /tmp/anim.pause")
    time.sleep(0.5)
    L.connect(size="100x30")
    time.sleep(1.5)
    local = render(L.journal(), 100, 30, True)
    check(local.rstrip() == L.screen().rstrip(), "S2 reattach at 100x30: local screen == holder mirror")
    rsh("sudo rm -f /tmp/anim.pause")
    L.send("\x03")
    L.wait_text("# ", 10)
    L.send("exit\r")
    time.sleep(0.3)
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "ssh exit")
    check(L.proc.returncode in (0, 130), f"S2 exit propagated (rc {L.proc.returncode})")
    gone = rsh(f"find $HOME/.pulse/run -name '{L.sid}*' | grep -c -E 'sock|json' || true").strip()
    check(gone == "0", "S2 holder socket/sidecar removed after exit")


def s3_bytes():
    """Pulse's integration sequences pass the holder byte-exact (marks only at
    ground)."""
    parts = []
    for i in range(1500):
        hexj = json.dumps({"e": i % 3, "n": i, "d": f"/root/dir{i}"}).encode().hex()
        parts.append(f"\x1b]133;A\x07root@rig:~# \x1b]133;B\x07cmd {i} héllo ✓ 日本\x1b[1;3{i%8}m c\x1b[0m\n"
                     f"\x1b]7717;hooktok;pre;{hexj}\x07\x1b]9;9;/root/dir{i}\x07\x1b]133;D;0\x07")
    payload = "".join(parts)
    rsh("cat > /tmp/hooks.payload", stdin=payload.encode())
    L = Local("a0000000-0000-0000-0000-000000000003")
    L.connect()
    L.wait_text("$ ")
    L.send("printf BEGIN-; cat /tmp/hooks.payload; printf END-\r")
    L.wait_text("END-", 60)
    time.sleep(0.5)
    j = L.journal()
    seg = j[j.rindex(b"BEGIN-") + 6: j.rindex(b"END-")]
    nmarks = len(mark_re(L.tok).findall(seg))
    stripped = mark_re(L.tok).sub(b"", seg)
    expect = payload.encode().replace(b"\n", b"\r\n")
    check(stripped == expect, f"S3 {len(expect)} B through the holder byte-identical (after removing {nmarks} marks)")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s5_dsr():
    """A VT query issued while detached is answered by the holder (exactly one
    responder)."""
    L = Local("a0000000-0000-0000-0000-000000000005")
    L.connect()
    L.wait_text("$ ")
    L.send("rm -f /tmp/dsr.txt; (sleep 3; printf '\\033[6n'; IFS= read -rs -d R -t 4 r; echo \"DSR=${r#*[} rc=$?\" > /tmp/dsr.txt)\r")
    time.sleep(0.8)
    L.kill()
    time.sleep(9)
    out = rsh("cat /tmp/dsr.txt").strip()
    check(re.match(r"DSR=\d+;\d+ rc=0", out) is not None, f"S5 detached DSR answered by the holder: {out!r}")
    L.connect()
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s5b_one_responder():
    """While attached, ONLY the client's terminal answers a query: the app
    gets exactly one reply (the holder's mirror stays silent)."""
    L = Local("a0000000-0000-0000-0000-00000000005b")
    L.answer_dsr = True
    L.connect()
    L.wait_text("$ ")
    L.send("rm -f /tmp/dsr2.txt; printf '\\033[6n'; IFS= read -rs -d R -t 3 r1; IFS= read -rs -d R -t 2 r2; "
           "echo \"R1=${r1#*[} R2=${r2#*[}\" > /tmp/dsr2.txt\r")
    time.sleep(6)
    out = rsh("cat /tmp/dsr2.txt").strip()
    check(out == "R1=5;7 R2=", f"S5b exactly one answer while attached (the client's): {out!r}")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s10_halfopen_query():
    """Phase 4: the PC lost power (relay frozen: sshd still holds a silent,
    live TCP connection and the holder believes it is attached). A query the
    app issues then must not hang: the client never answers, so after 3s the
    holder answers from its mirror and hands that client off."""
    relay = Relay(target_hostport())
    global SSH_ARGS
    saved = SSH_ARGS
    SSH_ARGS = list(saved)
    host = SSH_ARGS[-1]
    for i, a in enumerate(SSH_ARGS):
        if a == "-p":
            SSH_ARGS[i + 1] = str(relay.port)
    SSH_ARGS[-1] = host.split("@")[0] + "@127.0.0.1"
    L = Local("a0000000-0000-0000-0000-000000000010")
    try:
        L.connect()
    finally:
        SSH_ARGS = saved
    L.wait_text("$ ")
    L.send("rm -f /tmp/dsr3.txt; sleep 2; printf '\\033[6n'; IFS= read -rs -d R -t 10 r; echo \"DSR=${r#*[} rc=$?\" > /tmp/dsr3.txt\r")
    time.sleep(0.5)
    relay.frozen.set()  # the PC "loses power" before the query
    time.sleep(9)
    out = rsh("cat /tmp/dsr3.txt").strip()
    check(re.match(r"DSR=\d+;\d+ rc=0", out) is not None, f"S10 query during a half-open link answered by the holder: {out!r}")
    ls = rsh(f"{BIN} ls")
    mine = [json.loads(x) for x in ls.splitlines() if x.startswith("{") and L.sid in x]
    check(len(mine) == 1 and mine[0].get("attached") is False,
          "S10 the silent client was handed off")
    L.kill()
    rsh(f"{BIN} kill --id {L.sid}")


def s11_agent_socket():
    """Phase 4: a forwarded ssh agent survives reattach — the shell's
    SSH_AUTH_SOCK is a stable link the holder re-points at each connection's
    agent socket."""
    L = Local("a0000000-0000-0000-0000-000000000011")
    L.agent = "/tmp/fake-agent-1"
    L.connect()
    L.wait_text("$ ")
    L.send("echo SOCK=$SSH_AUTH_SOCK LINK=$(readlink $SSH_AUTH_SOCK)\r")
    L.wait_text("LINK=")
    first = [x for x in L.text().splitlines() if x.startswith("SOCK=")][-1]
    L.kill()
    L.agent = "/tmp/fake-agent-2"
    L.connect()
    L.send("echo SOCK2=$SSH_AUTH_SOCK LINK2=$(readlink $SSH_AUTH_SOCK)\r")
    L.wait_text("LINK2=")
    second = [x for x in L.text().splitlines() if x.startswith("SOCK2=")][-1]
    check(first.endswith("LINK=/tmp/fake-agent-1") and ".agent" in first, f"S11 stable agent link: {first}")
    check(second.endswith("LINK2=/tmp/fake-agent-2"), f"S11 re-pointed on reattach: {second}")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s6_security():
    """Another account cannot reach the session (dir, binary, socket)."""
    L = Local("a0000000-0000-0000-0000-000000000006")
    L.connect()
    L.wait_text("$ ")
    home = rsh("echo $HOME").strip()
    perms = rsh("stat -c '%a %n' $HOME/.pulse $HOME/.pulse/run $HOME/.pulse/run/* $HOME/.pulse/run/*/*.sock 2>&1 | head -8")
    check(all(int(l.split()[0], 8) & 0o077 == 0 for l in perms.strip().splitlines()), f"S6 perms: {perms.strip()!r}")
    sock = rsh(f"ls -d $HOME/.pulse/run/*/{L.sid}.sock").strip()
    out = as_user("mallory", f"ls {home}/.pulse/run 2>&1; python3 -c \"import socket;s=socket.socket(socket.AF_UNIX);s.connect('{sock}')\" 2>&1 | tail -1")
    if out is None:
        log("SKIP S6 cross-user checks (AS_USER not set)")
    else:
        check(out.count("ermission denied") >= 2, f"S6 mallory denied: {out.strip()!r}")
        # SO_PEERCRED ALONE: root passes every directory permission, so only
        # the holder's peer-uid check can refuse it. An `Ls` frame must get
        # no answer.
        probe = ("import socket,struct;s=socket.socket(socket.AF_UNIX);s.settimeout(3);"
                 f"s.connect('{sock}');s.sendall(struct.pack('<II',4,3))\n"
                 "try:\n d=s.recv(4096)\nexcept Exception as e:\n d=b''\n"
                 "print('ANSWERED' if d else 'REFUSED')")
        r = as_user("root", f"python3 -c \"{probe}\"")
        check(r is not None and "REFUSED" in r, f"S6 another uid (root) refused by SO_PEERCRED alone: {(r or '').strip()!r}")
        mine = rsh(f"python3 -c \"{probe}\"")
        check("ANSWERED" in mine, f"S6 positive control: the owner's own Ls is answered: {mine.strip()!r}")
    # The secret is in no argv, no environment and no file on the host; the
    # holder listens on no network socket.
    hexs = L.secret.hex()
    # The pattern is read from a file outside the scanned places, so the
    # scanning processes' own argv never contains it.
    as_user("root", f"umask 077; echo {hexs} > /root/s6.pat")
    hpid = rsh(f"cat $HOME/.pulse/run/*/{L.sid}.json").split('"pid":')[1].split(",")[0]
    # The scan must be able to READ what it scans: the holder is
    # non-dumpable, so its environ (and fd table) need CAP_SYS_PTRACE even
    # for root (CI's container grants it: rig.sh). A denied read is a
    # failure, never a clean scan (R16 CI: `2>/dev/null` hid the denials and
    # the scan "passed" without reading the holder).
    scan = as_user("root", f"cat /proc/{hpid}/environ > /dev/null && echo HOLDER-READABLE; "
                   f"grep -rlf /root/s6.pat /proc/[0-9]*/cmdline /proc/[0-9]*/environ {home}/.pulse /tmp 2>/root/s6.err | head -3; "
                   "echo DENIED=$(grep -c 'Permission denied' /root/s6.err); rm -f /root/s6.pat /root/s6.err; echo SCANNED")
    if scan is not None:
        check(scan.strip() == "HOLDER-READABLE\nDENIED=0\nSCANNED", f"S6 the secret is on no argv/environ/disk (every place read): {scan.strip()!r}")
        lst = as_user("root", "python3 -c \"import os,re\n"
                      f"fds=[os.readlink('/proc/{hpid}/fd/'+f) for f in os.listdir('/proc/{hpid}/fd')]\n"
                      "inos={m.group(1) for f in fds for m in [re.match(r'socket:\\[(\\d+)\\]',f)] if m}\n"
                      "ls=set()\n"
                      "for t in ('tcp','tcp6','udp','udp6'):\n"
                      "  for l in open('/proc/net/'+t).read().splitlines()[1:]:\n"
                      "    p=l.split()\n"
                      "    ls.add(p[9])\n"
                      "print('NETSOCKS', len(inos & ls))\"")
        check(lst is not None and "NETSOCKS 0" in lst, f"S6 the holder has no network socket: {(lst or '').strip()!r}")
    # Wrong secret from the right uid: refused — never into the held
    # session. R15 (A4, Astra 6): and, the session existing (this client
    # did not create it), NO plain shell either (R14 fell back to one: the
    # session's rc a second time) — attach-only, exit 8.
    M = Local(L.sid)
    M.connect(secret=b"\x00" * 32, expect=False)
    M.wait(lambda: M.proc.poll() is not None, 15, "the refused client's end")
    check(M.info is None and b"only attaches to it" in bytes(M.stream) and b"continuing without persistence" not in bytes(M.stream)
          and M.proc.returncode == 8,
          f"S6 wrong secret refused: no hattach, no shell — attach-only (rc {M.proc.returncode})")
    M.kill()
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s7_ink():
    """claude-style primary-screen renderer across a detach; then a fresh
    client with no local state."""
    ink = ("n=0; prev=0; while :; do [ -e /tmp/ink.pause ] && { sleep 0.1; continue; }; n=$((n+1)); "
           "if [ $prev -gt 0 ]; then i=0; while [ $i -lt $prev ]; do printf '\\033[2K\\033[1A'; i=$((i+1)); done; printf '\\033[2K\\033[G'; fi; "
           "if [ $((n % 10)) -eq 0 ]; then printf 'static line %d: tool output\\n' $((n/10)); fi; "
           "printf '\\033[36m* Thinking... frame %d\\033[0m\\n  step %d (%s)\\n\\033[7m> composer\\033[0m' $n $n \"$(whoami)\"; prev=2; sleep 0.05; done")
    rsh(f"rm -f /tmp/ink.pause; cat > /tmp/ink.sh <<'EOF'\n{ink}\nEOF")
    L = Local("a0000000-0000-0000-0000-000000000007")
    L.connect()
    L.wait_text("$ ")
    L.send("sudo su\r")
    L.wait_text("# ")
    L.send("bash /tmp/ink.sh\r")
    L.wait_text("static line 3")
    L.kill()
    log("[s7] detached 12s")
    time.sleep(12)
    L.connect()
    time.sleep(1)
    rsh("sudo touch /tmp/ink.pause")
    time.sleep(1)
    txt = render(L.journal(), 120, 35)
    nums = [int(x) for x in re.findall(r"^static line (\d+):", txt, re.M)]
    top = max(nums or [0])
    check(nums == list(range(1, top + 1)) and top > 10, f"S7 {top} static lines, each exactly once, contiguous")
    check(render(L.journal(), 120, 35, True).rstrip() == L.screen().rstrip(), "S7 local screen == holder mirror")
    F = Local(L.sid)
    F.secret = L.secret
    F.connect(since=False)
    time.sleep(1.5)
    ftxt = render(F.journal(), 120, 35)
    fnums = [int(x) for x in re.findall(r"^static line (\d+):", ftxt, re.M)]
    check(fnums == nums, f"S7 fresh client (no --since) gets the same {len(fnums)} static lines")
    L.wait(lambda: L.proc.poll() is not None, 10, "kicked client exits")
    check(L.proc.returncode == 4, f"S7 the previous client was kicked (rc {L.proc.returncode})")
    check(b";hkick;" in L.journal() or b"hkick" in bytes(L.stream), "S7 kicked client received hkick")
    rsh("sudo rm -f /tmp/ink.pause")
    F.send("\x03")
    # sudo's own pty (use_pty) drops input typed ahead of the root shell's
    # exit: wait for each prompt before typing the next line.
    F.wait(lambda: F.text().rstrip().endswith("#"), 10, "root prompt")
    F.send("exit\r")
    F.wait(lambda: F.text().rstrip().endswith("$"), 10, "user prompt")
    F.send("exit\r")
    F.wait(lambda: F.proc.poll() is not None, 15, "exit")


def mirror_screen(L):
    """The holder's mirror screen of `L`'s session (`screen`, which reads the
    session secret from stdin — never on a command line). Refused or
    unreachable: empty."""
    return rsh(f"{BIN} screen --id {L.sid} 2>/dev/null; true", stdin=(L.secret.hex() + "\n").encode())


def holder_stat(sid):
    """(ring bytes, VmRSS kB) of the holder of `sid`."""
    ls = rsh(f"{BIN} ls")
    line = [l for l in ls.splitlines() if sid in l]
    if not line:
        return None, None
    v = json.loads(line[0])
    rss = rsh(f"awk '/VmRSS/{{print $2}}' /proc/{v['holder']}/status").strip()
    return v.get("ring"), int(rss or 0)


def seq_report(nums, last):
    """What a run of numbered lines looks like against `range(first, last+1)`:
    ok, and a one-line account (count, first, last, the first break and its
    neighbourhood, duplicates, gaps)."""
    if not nums:
        return False, "no numbered lines at all"
    ok = nums[-1] == last and nums == list(range(nums[0], last + 1))
    brk = next((i for i in range(1, len(nums)) if nums[i] != nums[i - 1] + 1), None)
    dup = len(nums) - len(set(nums))
    gaps = sum(1 for i in range(1, len(nums)) if nums[i] > nums[i - 1] + 1)
    where = f", first break at #{brk}: {nums[max(0, brk - 3):brk + 3]}" if brk is not None else ""
    return ok, f"{len(nums)} lines, first {nums[0]}, last {nums[-1]} (want {last}){where}, duplicates {dup}, gaps {gaps}"


def s8_flood():
    """A detached flood far beyond a (4 MiB) ring: eviction really happens,
    the image says some output was not kept, the tail is contiguous, the
    reattach is fast and the holder's memory stays bounded."""
    L = Local("a0000000-0000-0000-0000-000000000008")
    L.extra = " --ring-mb 4"
    L.connect()
    L.wait_text("$ ")
    L.send("sleep 2; seq 1 1500000 | awk '{printf \"\\033[3%dmc%d\\033[0m\\n\", NR%7+1, $1}'; seq 1 1500000; echo FLOODDONE\r")
    time.sleep(1)
    L.kill()
    # R16 (CI): the reattach waits for the HOLDER-side witness that the
    # flood is over — its mirror shows FLOODDONE (`screen`) — never a fixed
    # sleep: on a slow runner the flood was still streaming at the reattach
    # 20 s later, and this check became a seam-under-flood check by accident
    # (that guarantee is pinned on purpose by S36).
    t0 = time.time()
    while "FLOODDONE" not in mirror_screen(L):
        if time.time() - t0 > 180:
            check(False, "S8 premise: the detached flood never finished (180 s)")
            rsh(f"{BIN} kill --id {L.sid}")
            return
        time.sleep(1)
    log(f"[s8] the flood finished {time.time() - t0:.1f}s after the detach")
    ring, rss = holder_stat(L.sid)
    check(ring is not None and ring <= 5 << 20 and rss < 64 * 1024, f"S8 ring {ring} B, holder RSS {rss} kB (4 MiB ring)")
    t0 = time.time()
    L.connect()
    dt = time.time() - t0
    L.wait_text("FLOODDONE", 30)
    check(dt < 5, f"S8 reattach after ~25 MB detached took {dt:.2f}s (build {L.info.get('build_ms')} ms)")
    check(L.info.get("gap") is True, f"S8 the image reports the evicted output (gap={L.info.get('gap')})")
    txt = render(L.journal(), 120, 35)
    nums = [int(x) for x in re.findall(r"^(\d+)$", txt, re.M)]
    ok, why = seq_report(nums, 1500000)
    if not ok:
        # Diagnose: the same check on the raw bytes after the reattach seam
        # (the reattach image and the live stream), no terminal render.
        raw = [int(x) for x in re.findall(rb"(?:^|\n)(\d+)\r?(?=\n)", bytes(L.after))]
        log(f"[s8] seam at byte {len(L.base)} of {len(L.journal())}; render: {why}")
        log(f"[s8] raw after the seam: {seq_report(raw, 1500000)[1]}")
    check(ok, f"S8 contiguous tail kept: {why}")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s36_reattach_mid_flood():
    """The reattach seam UNDER AN ACTIVE FLOOD: detached while a paced flood
    of numbered lines streams, reattached while it still runs (witness: the
    flood's own process seen alive before AND after the reattach, and the
    image ends before its last line), then the rest arrives live. The
    rendered journal's numbered lines must be exactly contiguous and
    duplicate-free up to the last line — nothing lost or doubled where the
    image ends and the live stream begins."""
    N = 2000000
    L = Local("a0000000-0000-0000-0000-000000000036")
    L.extra = " --ring-mb 4"
    L.connect()
    L.wait_text("$ ")
    # Paced (a short pause every 20000 lines): long enough to reattach into.
    L.send(f"sleep 1; seq 1 {N} | awk '{{print; if (NR % 20000 == 0) system(\"sleep 0.05\")}}'; echo MIDFLOODDONE\r")
    L.wait_text("\n20000\n", 30)
    L.kill()
    time.sleep(1.5)
    alive = lambda: rsh(f"pgrep -f 'seq 1 {N}' >/dev/null && echo RUNNING || echo GONE").strip()
    before = alive()
    L.connect()
    after = alive()
    image_done = "MIDFLOODDONE" in bytes(L.after).decode(errors="replace")
    check(before == "RUNNING" and after == "RUNNING" and not image_done,
          f"S36 premise: reattached DURING the flood (before {before}, after {after}, done in the image {image_done})")
    L.wait(lambda: b"MIDFLOODDONE" in bytes(L.after), 180, "the flood's end, live")
    time.sleep(0.5)
    txt = render(L.journal(), 120, 35)
    nums = [int(x) for x in re.findall(r"^(\d+)$", txt, re.M)]
    ok, why = seq_report(nums, N)
    if not ok:
        raw = [int(x) for x in re.findall(rb"(?:^|\n)(\d+)\r?(?=\n)", bytes(L.after))]
        log(f"[s36] seam at byte {len(L.base)} of {len(L.journal())}; raw after the seam: {seq_report(raw, N)[1]}")
    check(ok, f"S36 the seam under a flood: {why}")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s13_osc_flood():
    """A stray UNTERMINATED OSC (one `ESC ]` in a log) followed by plain
    output while detached: the holder stays within its memory cap (it
    used to grow without bound and get OOM-killed with the session)."""
    L = Local("a0000000-0000-0000-0000-000000000013")
    L.extra = " --ring-mb 4"
    L.connect()
    L.wait_text("$ ")
    L.send("sleep 1; printf '\\033]0;stray never terminated '; yes 'plain log line with nothing special in it' | head -c 60000000; echo; echo OSCDONE\r")
    time.sleep(0.3)
    L.kill()
    peak_ring, peak_rss = 0, 0
    for _ in range(90):
        time.sleep(1)
        ring, rss = holder_stat(L.sid)
        if ring is None:
            break
        peak_ring, peak_rss = max(peak_ring, ring), max(peak_rss, rss)
        if "OSCDONE" in mirror_screen(L) or rsh("pgrep -f 'yes plain log' || echo none").strip() == "none":
            break
    ring, rss = holder_stat(L.sid)
    check(ring is not None, "S13 the holder survived the flood")
    check(peak_ring <= (5 << 20) and peak_rss < 96 * 1024, f"S13 peak ring {peak_ring} B, peak RSS {peak_rss} kB (4 MiB cap)")
    L.connect()
    # The stray string is still open — for the mirror, the image AND the
    # client alike (a real terminal swallows everything until its BEL too):
    # a BEL ends it, and the session answers.
    L.send("printf '\\a'; echo AFTER=$((40+2))\r")
    L.wait_text("AFTER=42", 20)
    check(True, "S13 the session still answers after the flood")
    check(render(L.journal(), 120, 35, True).rstrip() == L.screen().rstrip(), "S13 local screen == holder mirror after the stray string")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s14_query_then_disconnect():
    """A query is pending (unanswered) when the client disconnects normally:
    the holder answers it exactly once — never zero responders."""
    L = Local("a0000000-0000-0000-0000-000000000014")
    L.connect()
    L.wait_text("$ ")
    L.send("rm -f /tmp/dsr4.txt; sleep 1; printf '\\033[6n'; IFS= read -rs -d R -t 6 r1; IFS= read -rs -d R -t 2 r2; "
           "echo \"R1=${r1#*[} R2=${r2#*[}\" > /tmp/dsr4.txt\r")
    time.sleep(1.6)  # the query is out; this client never answers it
    L.kill()       # an ordinary disconnect, well before QUERY_WAIT
    time.sleep(9)
    out = rsh("cat /tmp/dsr4.txt").strip()
    check(re.match(r"R1=\d+;\d+ R2=$", out) is not None, f"S14 the pending query answered exactly once after the disconnect: {out!r}")
    L.connect()
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def upload_bin(path):
    data = open(path, "rb").read()
    sha = hashlib.sha256(data).hexdigest()
    rsh(f"umask 077; d=$HOME/.pulse/rt/{sha[:12]}; mkdir -p $d && cat > $d/pulse-hold && chmod 700 $d/pulse-hold", stdin=data)
    return sha, f"$HOME/.pulse/rt/{sha[:12]}/pulse-hold"


def s9_skew():
    """Version skew with a GENUINELY incompatible build (the next wire
    protocol): a session held by today's holder, attached by the next
    version's client. That client must re-execute the holder's own binary
    (found by hash, verified) — and say so — keep the same shell, and its
    gc must not delete the live holder's binary."""
    if not HOLD_BIN_NEXT:
        check(False, "S9 needs HOLD_BIN_NEXT (cargo build --features test-proto-next)")
        return
    nsha, nbin = upload_bin(HOLD_BIN_NEXT)
    check(nsha != SHA, "S9 the next build is a different binary")
    L = Local("a0000000-0000-0000-0000-000000000009")
    # R11 (A5): a session an earlier, failed run left under this id (its
    # secret is not ours: "attach REFUSED: wrong session secret") is ended
    # first, and this run's is ended whatever happens below.
    rsh(f"{BIN} kill --id {L.sid} >/dev/null 2>&1")
    on_cleanup(f"{BIN} kill --id {L.sid} >/dev/null 2>&1")
    L.connect()
    L.wait_text("$ ")
    L.send("echo SKEW1=$$\r")
    L.wait_text("SKEW1=")
    p1 = re.search(r"SKEW1=(\d+)", L.text()).group(1)
    L.kill()
    L.err = bytearray()
    # R10 (Astra 9): the INVOKED build is marked used before it re-executes
    # the holder's build — dated old here, it must be fresh after the attach.
    rsh_ok(f"touch -d '2020-01-01' {nbin}")
    L.connect(bin_=nbin)
    nage = int(rsh_ok(f"echo $(( $(date +%s) - $(stat -c %Y {nbin}) ))").strip())
    check(nage < 600, f"S9 the invoked next build was marked used before it re-executed the holder's build (marked {nage}s ago)")
    L.send("echo SKEW2=$$\r")
    L.wait_text("SKEW2=")
    p2 = re.search(r"SKEW2=(\d+)", L.text()).group(1)
    # ssh -tt: the client's stderr arrives on the pty (the stream).
    err = (bytes(L.err) + bytes(L.stream)).decode(errors="replace")
    check("attaching through its own binary" in err and "re-exec failed" not in err,
          f"S9 the next-protocol client re-executed the holder's own build: {err.strip()[:200]!r}")
    check(p1 == p2, f"S9 same shell after a protocol-skewed attach ({p1} == {p2})")
    check(L.info.get("build") == SHA, "S9 the attach was handled by the live holder's build")
    # A NEWER unreferenced build too (an old directory, an old binary): gc
    # keeps the newest "other" build anyway, so without it the live build's
    # survival would prove nothing. R10 (Neon 2 N9-5): and an OLDER aged
    # one, which gc must collect — "removed 0" alone is also what a gc that
    # collected nothing at all (an unattributable session) prints.
    # The live build dated old too: gc spares any directory touched in the
    # last minutes (an upload may be setting it up), which would protect a
    # just-uploaded build whatever gc thought of it.
    rt = "$HOME/.pulse/rt"
    # The default build's date is restored: back-dated, it is no longer the
    # newest "other" build once its session ends, and a later gc of another
    # build (S15's next-build attach) would collect it whenever the rig still
    # holds any newer build (an earlier run's) — every later scenario would
    # then exec a missing binary (round 8: s15–s22 `hattach` timeouts).
    # R11 (A5, Astra): registered BEFORE the setup and run whatever happens
    # (R10 restored only when every check before it had run without
    # raising); the harness then checks the rig's default build itself.
    on_cleanup(f"{BIN} kill --id {L.sid} >/dev/null 2>&1; touch {rt}/{H12}/pulse-hold {rt}/{H12}; rm -rf {rt}/222222222222 {rt}/dddddddddddd {rt}/{nsha[:12]}")
    on_cleanup_fn(L.kill)
    # R11 (A5, Astra): every iteration's failure ends the setup (R10's loop
    # reported only its LAST iteration's status).
    # (Harness fault "s9-loop": the FIRST iteration fails, silently.)
    pre = "[ $b != 222222222222 ] && " if fault("s9-loop") else ""
    rsh_ok(f"for b in 222222222222 dddddddddddd; do {pre}mkdir -p {rt}/$b && cp {BIN} {rt}/$b/pulse-hold || exit 1; done && "
           f"test -f {rt}/222222222222/pulse-hold && test -f {rt}/dddddddddddd/pulse-hold && "
           f"touch -d '2021-01-01' {rt}/222222222222/pulse-hold {rt}/222222222222 && "
           f"touch -d '2019-01-01' {rt}/dddddddddddd/pulse-hold {rt}/dddddddddddd && "
           f"touch -d '2020-06-01' {rt}/{H12}/pulse-hold {rt}/{H12}")
    if fault("s9-raise"):
        raise RuntimeError("harness fault s9-raise (the restoration must still run)")
    gc = rsh_ok(f"{nbin} gc && (test -f {rt}/{H12}/pulse-hold && echo LIVE-BINARY-PRESENT; test -e {rt}/dddddddddddd || echo AGED-GONE)")
    # (Its own "collected" line is not required: the attach's background gc
    # may have taken the aged build first. A "kept … : <why>" line exists
    # only when the build phase ran — never on an unattributable session.)
    check("gc: no build collected" not in gc and "AGED-GONE" in gc,
          f"S9 premise: gc collected builds at all (the aged one is gone): {gc.strip()!r}")
    check(f"gc: kept {H12}: a session runs it" in gc and "LIVE-BINARY-PRESENT" in gc,
          f"S9 gc by the next build keeps the live holder's binary (pulse-hold itself): {gc.strip()!r}")
    rsh_ok(f"touch {rt}/{H12}/pulse-hold {rt}/{H12} && rm -rf {rt}/222222222222 {rt}/dddddddddddd")
    hage = int(rsh_ok(f"echo $(( $(date +%s) - $(stat -c %Y {rt}/{H12}/pulse-hold) ))").strip())
    check(hage < 600, f"S9 the default build's date is restored ({hage}s ago)")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s12_stale_sidecar():
    """A sidecar left behind (reboot, crash) whose pid is now some other
    process of ours and whose build differs: the attach must NOT exec
    anything on its say-so — it creates a fresh session."""
    if not HOLD_BIN_NEXT:
        check(False, "S12 needs HOLD_BIN_NEXT")
        return
    nsha, _ = upload_bin(HOLD_BIN_NEXT)
    sid = "a0000000-0000-0000-0000-000000000012"
    rsh("nohup sleep 300 >/dev/null 2>&1 & echo $! > /tmp/s12.pid")
    pid = rsh("cat /tmp/s12.pid").strip()
    boot = rsh("cat /proc/sys/kernel/random/boot_id").strip()
    run = rsh("ls -d $HOME/.pulse/run/*/ | head -1").strip()
    rsh(f"printf '%s' '{{\"pid\":{pid},\"proto\":2,\"build\":\"{nsha}\",\"boot\":\"{boot}\"}}' > {run}{sid}.json")
    L = Local(sid)
    L.connect()
    # ssh -tt: the client's stderr arrives on the pty (the stream).
    err = (bytes(L.err) + bytes(L.stream)).decode(errors="replace")
    check(L.info.get("created") is True and "attaching through" not in err,
          f"S12 a stale sidecar (live unrelated pid, other build) is not followed: created={L.info.get('created')} err={err.strip()[:160]!r}")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")
    rsh(f"kill {pid}; rm -rf $HOME/.pulse/rt/{nsha[:12]}")


def s15_faults():
    """Fault containment (the test build, HOLD_BIN_NEXT, carries the
    `test-faults` hooks): a panic in the engine does not end the session; a
    failed fork() ends only the would-be holder (never signals the user's
    other processes); geometry from the wire is clamped."""
    if not HOLD_BIN_NEXT:
        check(False, "S15 needs HOLD_BIN_NEXT (cargo build --features test-proto-next,test-faults)")
        return
    nsha, nbin = upload_bin(HOLD_BIN_NEXT)
    L = Local("a0000000-0000-0000-0000-000000000015")
    L.connect(bin_=nbin)
    L.wait_text("$ ")
    L.send("echo BEFORE=$$; printf '\\033]7719;panic\\007'; echo AFTER-PANIC=$$\r")
    L.wait_text("AFTER-PANIC=", 20)
    ls = rsh(f"{nbin} ls")
    check(L.sid in ls and L.proc.poll() is None, "S15 an engine panic left the session (and its holder) running")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")
    # fork() fails inside the holder: the attach falls back to a plain shell,
    # and a sentinel process of the same user survives (no kill(-1)).
    rsh("nohup sleep 300 >/dev/null 2>&1 & echo $! > /tmp/s15.pid")
    sentinel = rsh("cat /tmp/s15.pid").strip()
    F = Local("a0000000-0000-0000-0000-000000000016")
    F.connect(bin_=f"env PULSE_HOLD_TEST_FORKFAIL=1 {nbin}", expect=False)
    time.sleep(8)
    out = bytes(F.stream).decode(errors="replace")
    check("continuing without persistence" in out and F.info is None, f"S15 a failed fork degrades to a plain shell: {out[-160:]!r}")
    alive = rsh(f"kill -0 {sentinel} && echo ALIVE || echo DEAD").strip()
    check(alive == "ALIVE", "S15 the user's other processes were not signalled")
    F.kill()
    rsh(f"kill {sentinel}; rm -rf $HOME/.pulse/rt/{nsha[:12]}")
    # Geometry clamp: an absurd --size never reaches the allocator.
    G = Local("a0000000-0000-0000-0000-000000000017")
    G.connect(size="60000x60000")
    gls = [json.loads(x) for x in rsh(f"{BIN} ls").splitlines() if x.startswith("{") and G.sid in x]
    check(gls and gls[0].get("size") == "1000x500", f"S15 geometry clamped: {gls[0].get('size') if gls else None}")
    G.send("exit\r")
    G.wait(lambda: G.proc.poll() is not None, 15, "exit")


def s16_machines_and_ctl():
    """A home shared by two machines: this machine's gc and ls never touch
    the other machine's sessions, and their builds are protected. A ctl
    client that sends its frame and half-closes still gets the reply. A
    NEWER build's `kill` ends an older session (it re-execs that build)."""
    # R11 (A5): restored whatever happens below (R10 removed these only at
    # the end of a setup chain that had to succeed first).
    on_cleanup("rm -rf $HOME/.pulse/run/ffffffffffffffff $HOME/.pulse/rt/000000000000 $HOME/.pulse/rt/111111111111 $HOME/.pulse/rt/eeeeeeeeeeee")
    other = rsh_ok("d=$HOME/.pulse/run/ffffffffffffffff; mkdir -p $d && chmod 700 $d && "
                "printf '{\"pid\":999999,\"proto\":1,\"build\":\"%s\"}' " + "0" * 64 + " > $d/a0000000-0000-0000-0000-0000000000ff.json && "
                ": > $d/a0000000-0000-0000-0000-0000000000ff.sock && mkdir -p $HOME/.pulse/rt/000000000000 && "
                "cp " + BIN + " $HOME/.pulse/rt/000000000000/pulse-hold && touch -d '2020-01-01' $HOME/.pulse/rt/000000000000/pulse-hold && "
                # (directories dated old: gc leaves a just-made directory to
                # an upload that may be setting it up)
                "touch -d '2020-01-01' $HOME/.pulse/rt/000000000000 && "
                # a NEWER unreferenced build: gc keeps the newest "other" one
                # anyway, so the protected one must not be that one (R10:
                # its binary dated old too — a fresh one is "recently used",
                # kept for that, and then no "newest other" is kept at all)
                "mkdir -p $HOME/.pulse/rt/111111111111 && cp " + BIN + " $HOME/.pulse/rt/111111111111/pulse-hold && "
                "touch -d '2021-01-01' $HOME/.pulse/rt/111111111111/pulse-hold $HOME/.pulse/rt/111111111111 && "
                # R10 (Neon 2 N9-5): an OLDER aged build gc must collect —
                # "removed 0" alone is also what a gc that collected nothing
                # at all (an unattributable session) prints
                "mkdir -p $HOME/.pulse/rt/eeeeeeeeeeee && cp " + BIN + " $HOME/.pulse/rt/eeeeeeeeeeee/pulse-hold && "
                "touch -d '2019-01-01' $HOME/.pulse/rt/eeeeeeeeeeee/pulse-hold $HOME/.pulse/rt/eeeeeeeeeeee && "
                + BIN + " gc && ls $d && (test -f $HOME/.pulse/rt/000000000000/pulse-hold && echo PROTECTED-BINARY-PRESENT; "
                "test -e $HOME/.pulse/rt/eeeeeeeeeeee || echo AGED-GONE)")
    check("gc: no build collected" not in other and "AGED-GONE" in other,
          f"S16 premise: gc collected builds at all (the aged one is gone): {other.strip()!r}")
    check("a0000000-0000-0000-0000-0000000000ff.json" in other and "a0000000-0000-0000-0000-0000000000ff.sock" in other,
          f"S16 another machine's sidecar and socket survive this machine's gc: {other.strip()!r}")
    check("gc: kept 000000000000: a session runs it" in other and "PROTECTED-BINARY-PRESENT" in other,
          f"S16 a build another machine's session runs is protected by gc (pulse-hold itself): {other.strip()!r}")
    rsh_ok("rm -rf $HOME/.pulse/run/ffffffffffffffff $HOME/.pulse/rt/000000000000 $HOME/.pulse/rt/111111111111 $HOME/.pulse/rt/eeeeeeeeeeee")
    L = Local("a0000000-0000-0000-0000-000000000018")
    L.connect()
    L.wait_text("$ ")
    probe = ("import socket,struct,glob;s=socket.socket(socket.AF_UNIX);s.settimeout(5);"
             f"s.connect(glob.glob('/home/*/.pulse/run/*/{L.sid}.sock')[0]);s.sendall(struct.pack('<II',4,3));"
             "s.shutdown(socket.SHUT_WR)\n"
             "try:\n d=s.recv(65536)\nexcept Exception:\n d=b''\n"
             "print('REPLY' if d else 'NOREPLY')")
    r = rsh(f"python3 -c \"{probe}\"")
    check("REPLY" in r and "NOREPLY" not in r, f"S16 a half-closed ctl client still gets its reply: {r.strip()!r}")
    if HOLD_BIN_NEXT:
        nsha, nbin = upload_bin(HOLD_BIN_NEXT)
        L.kill()
        k = rsh(f"{nbin} kill --id {L.sid}; echo rc=$?")
        check(f"killed {L.sid}" in k and "rc=0" in k, f"S16 a newer build's kill ends an older session: {k.strip()[:200]!r}")
        rsh(f"rm -rf $HOME/.pulse/rt/{nsha[:12]}")
    else:
        L.send("exit\r")


def exit_kill():
    """`kill` ends a session; a deliberate exit reports hexit with its code."""
    L = Local("a0000000-0000-0000-0000-00000000000a")
    L.connect()
    L.wait_text("$ ")
    L.send("exit 7\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")
    check(b";hexit;" in L.journal() and L.proc.returncode == 7, f"EXIT hexit + rc propagated (rc {L.proc.returncode})")
    K = Local("a0000000-0000-0000-0000-00000000000b")
    K.connect()
    K.wait_text("$ ")
    K.kill()
    out = rsh(f"{BIN} kill --id {K.sid}; echo rc=$?; sleep 1; {BIN} ls")
    check(f"killed {K.sid}" in out and "rc=0" in out, f"KILL acknowledged: {out.strip()[:120]!r}")
    check(K.sid not in out.split("rc=0", 1)[-1], f"KILL ends a detached session: {out.strip()[:200]!r}")
    again = rsh(f"{BIN} kill --id {K.sid}; echo rc=$?")
    check(f"absent {K.sid}" in again and "rc=0" in again, f"KILL of a gone session is a verified absence: {again.strip()!r}")


def holder_pid(sid):
    return rsh(f"cat $HOME/.pulse/run/*/{sid}.json").split('"pid":')[1].split(",")[0].strip()


def s17_query_matching():
    """Round 2 (A6): two queries are out while attached. The client sends an
    arrow key, then answers ONE of them (its reply split across two input
    frames), then disconnects normally. The holder answers the other one
    exactly once — and never the one the client answered."""
    L = Local("a0000000-0000-0000-0000-000000000021")
    L.connect()
    L.wait_text("$ ")
    L.send("rm -f /tmp/q17.txt; sleep 1; printf '\\033[6n\\033[c'; IFS= read -rs -d X -t 7 all; "
           "printf '%s' \"$all\" | od -An -tx1 > /tmp/q17.txt\r")
    time.sleep(1.6)        # both queries are out; this client answers only DA
    L.send(b"\x1b[A")      # an arrow key settles nothing
    time.sleep(0.3)
    L.send(b"\x1b[?6")     # the DA reply, in two frames
    time.sleep(0.3)
    L.send(b"2;22c")
    time.sleep(0.3)
    L.kill()               # an ordinary disconnect, well before QUERY_WAIT
    time.sleep(9)
    got = bytes.fromhex("".join(rsh("cat /tmp/q17.txt").split()) or "")
    cpr = len(re.findall(rb"\x1b\[\d+;\d+R", got))
    da = len(re.findall(rb"\x1b\[\?[\d;]*c", got))
    check(cpr == 1 and da == 1 and b"\x1b[A" in got,
          f"S17 each query answered exactly once (CPR by the holder {cpr}, DA by the client {da}): {got!r}")
    L.connect()
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s18_idle_mark_after_reattach():
    """Round 2 (A13/N1): reattaching to an IDLE session (nothing new to show)
    still yields a checkpoint-grade (idle) mark once the stream is quiet."""
    L = Local("a0000000-0000-0000-0000-000000000022")
    L.connect()
    L.wait_text("$ ")
    time.sleep(1.5)
    L.kill()
    time.sleep(1)
    L.connect()
    time.sleep(2)
    marks = [unhex(m.group(1)) for m in mark_re(L.tok).finditer(bytes(L.stream))]
    check(any(m.get("idle") for m in marks), f"S18 an idle reattach gets an idle mark: {marks}")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s19_long_string_attached():
    """Round 2 (Opus-B N2): a long legitimate string (a 300 KB inline image)
    while attached gets no holder mark inside it, and none of its payload
    ever renders as text."""
    L = Local("a0000000-0000-0000-0000-000000000023")
    L.connect()
    L.wait_text("$ ")
    L.send("printf '\\033]1337;File=inline=1:'; head -c 300000 /dev/zero | tr '\\0' A; printf '\\007'; echo; echo LONG$((1+1))DONE\r")
    L.wait_text("LONG2DONE", 30)
    j = L.journal()
    s = j.index(b"\x1b]1337;File")
    e = j.index(b"\x07", s)
    check(b"\x1b]7717" not in j[s:e], f"S19 no holder mark inside a 300 KB OSC ({j[s:e].count(b'hmark')} found)")
    check("AAAA" not in render(j, 120, 35), "S19 the payload never renders as text")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s20_typeahead_before_secret():
    """Round 2 (B2): keys typed into the terminal before the attach client
    even asked for the secret reach the session — once, in order."""
    L = Local("a0000000-0000-0000-0000-000000000024")
    rsh(f"{BIN} kill --id {L.sid}")  # a session an earlier failed run left behind
    L.typeahead = b"echo TA$((2+3))X\recho TB$((3+4))Y\r"
    L.connect()
    L.wait_text("TB7Y", 20)
    t = L.text()
    check(t.count("TA5X") == 1 and t.count("TB7Y") == 1 and t.index("TA5X") < t.index("TB7Y"),
          f"S20 type-ahead before the secret ran once, in order: {t.count('TA5X')}/{t.count('TB7Y')}")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s21_reopened_tty():
    """Round 2 (B4): the session closes every handle on its terminal, then a
    process reopens /dev/tty and writes: the output still reaches the client
    (the hung-up master is looked at again)."""
    L = Local("a0000000-0000-0000-0000-000000000025")
    L.cmd = "sh -c 'exec </dev/null >/dev/null 2>/dev/null; sleep 2; echo REOPEN$((4+4)) >/dev/tty; sleep 20'"
    L.connect()
    try:
        L.wait_text("REOPEN8", 12)
        ok = True
    except TimeoutError:
        ok = False
    check(ok, "S21 output written to a reopened terminal reaches the client")
    L.kill()
    rsh(f"{BIN} kill --id {L.sid}")


def s22_exit_behind_backlog():
    """Round 2 (B4/N11): a deliberate exit right after a burst, while the
    client is stalled for longer than the old 1 s flush: `hexit` still
    arrives (an EOF instead would read as a dropped link)."""
    L = Local("a0000000-0000-0000-0000-000000000026")
    L.connect()
    L.wait_text("$ ")
    hp = holder_pid(L.sid)
    L.send("sleep 1; head -c 3000000 /dev/zero | tr '\\0' x | fold -w 100; exit 7\r")
    time.sleep(0.5)
    # ([a]ttach: the pattern must not match this very shell's command line)
    stop = f"for p in $(pgrep -f '[a]ttach --id {L.sid}'); do [ $p != {hp} ] && kill -{{sig}} $p; done; true"
    rsh(stop.replace("{sig}", "STOP"))
    time.sleep(4)
    rsh(stop.replace("{sig}", "CONT"))
    L.wait(lambda: L.proc.poll() is not None, 90, "exit")
    check(L.proc.returncode == 7 and b";hexit;" in L.journal(),
          f"S22 hexit + rc after a stalled burst (rc {L.proc.returncode}, hexit {b';hexit;' in L.journal()})")


def s23_gc_races():
    """Round 2 (B4/N5): gc never sweeps a session whose creator holds its
    lock (a holder starting up); it recognises the uploaders' `.up.` temps
    (an upload in flight keeps its directory) and ages out abandoned ones."""
    sid = "a0000000-0000-0000-0000-000000000027"
    run = rsh_ok("ls -d $HOME/.pulse/run/*/ | head -1").strip()
    # R10 (Astra): barriers, not sleeps — the creator stand-in says when it
    # HOLDS the lock, and releases it only when told (and says so).
    holder = ("import fcntl, os, time\n"
              f"f = os.open('{run}{sid}.lock', os.O_RDWR | os.O_CREAT, 0o600)\n"
              "fcntl.flock(f, fcntl.LOCK_EX)\n"
              "open('/tmp/s23.held', 'w').close()\n"
              "t = time.time()\n"
              "while not os.path.exists('/tmp/s23.release') and time.time() - t < 60:\n"
              "    time.sleep(0.05)\n"
              "fcntl.flock(f, fcntl.LOCK_UN)\n"
              "os.close(f)\n"
              "open('/tmp/s23.released', 'w').close()\n")
    rsh_ok("rm -f /tmp/s23.held /tmp/s23.release /tmp/s23.released && cat > /tmp/s23.py", stdin=holder.encode())
    rsh_ok(f": > {run}{sid}.log && (nohup python3 /tmp/s23.py >/dev/null 2>&1 &)")

    def remote_file(path):
        return rsh_ok(f"i=0; while [ $i -lt 400 ] && [ ! -e {path} ]; do sleep 0.05; i=$((i+1)); done; [ -e {path} ] && echo YES || echo NO").strip() == "YES"

    check(remote_file("/tmp/s23.held"), "S23 premise: the creator stand-in holds the session's lock")
    out = rsh_ok(f"{BIN} gc >/dev/null; ls {run}")
    check(f"{sid}.log" in out, "S23 gc leaves a session alone while its creator holds the lock")
    rsh_ok(": > /tmp/s23.release")
    check(remote_file("/tmp/s23.released"), "S23 premise: the creator stand-in released the lock")
    out = rsh_ok(f"{BIN} gc >/dev/null; ls {run}")
    check(f"{sid}.log" not in out, "S23 …and sweeps it once nobody holds the lock")
    rt = "$HOME/.pulse/rt"
    # R11 (A5): restored whatever happens below; and every setup step's
    # failure is the setup's (R10: `;` and a loop hid all but the last).
    on_cleanup(f"rm -rf {rt}/333333333333 {rt}/444444444444")
    setup = (f"for b in 333333333333 444444444444; do mkdir -p {rt}/$b && cp {BIN} {rt}/$b/pulse-hold || exit 1; done && "
             f"touch -d '2020-01-01' {rt}/333333333333/pulse-hold && touch -d '2021-01-01' {rt}/444444444444/pulse-hold && "
             f": > {rt}/333333333333/.up.AbC123 && touch -d '2020-01-01' {rt}/333333333333 {rt}/444444444444")
    rsh_ok(setup)
    out = rsh_ok(f"{BIN} gc && ls -a {rt}/333333333333")
    check("gc: removed" in out, f"S23 premise: gc ran: {out.split()!r}")
    check("pulse-hold" in out and ".up.AbC123" in out, f"S23 an upload in flight (.up. temp) keeps its build directory: {out.split()!r}")
    out = rsh_ok(f"touch -d '2020-01-01' {rt}/333333333333/.up.AbC123 {rt}/333333333333 && {BIN} gc && (ls -a {rt}/333333333333 2>/dev/null || true)")
    check("gc: removed" in out, f"S23 premise: gc ran: {out.split()!r}")
    check(".up.AbC123" not in out, f"S23 an abandoned upload temp is aged out: {out.split()!r}")
    rsh(f"rm -rf {rt}/333333333333 {rt}/444444444444")


def pipe_frame(kind, payload):
    return b"P\x01" + bytes([kind, 0]) + len(payload).to_bytes(4, "little") + payload


def s24_pipe_lane():
    """Round 2: the framed pipe lane end to end (`attach --pipe` over
    `ssh -T`, exactly what pulse.exe speaks): READY first, HELLO carries the
    secret and token, the session is created and runs commands, its exit
    arrives as an EXIT frame with the code."""
    sid = "a0000000-0000-0000-0000-000000000028"
    secret = secrets.token_bytes(32)
    tok = "beef" + secrets.token_hex(4)
    p = subprocess.Popen(["ssh", "-T", "-o", "BatchMode=yes", *SSH_ARGS,
                          f"PULSE_HTOK=feed{secrets.token_hex(4)} exec {BIN} attach --id {sid} --create --pipe -- bash -l"],
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
    frames, buf, lock = [], bytearray(), threading.Lock()

    def pump():
        while True:
            b = p.stdout.read1(65536) if hasattr(p.stdout, "read1") else p.stdout.read(65536)
            if not b:
                break
            with lock:
                buf.extend(b)
                while len(buf) >= 8:
                    n = int.from_bytes(buf[4:8], "little")
                    if len(buf) < 8 + n:
                        break
                    frames.append((buf[2], bytes(buf[8:8 + n])))
                    del buf[:8 + n]

    threading.Thread(target=pump, daemon=True).start()

    def wait(pred, t, what):
        end = time.time() + t
        while time.time() < end:
            with lock:
                if pred():
                    return True
            time.sleep(0.05)
        raise TimeoutError(what)

    def out():
        return b"".join(f[1] for f in frames if f[0] == 4)

    try:
        wait(lambda: any(f[0] == 9 for f in frames), 20, "READY")
        check(frames[0][0] == 9, f"S24 READY is the first frame: {frames[0][0]}")
        hello = json.dumps({"secret": secret.hex(), "cols": 100, "rows": 30, "term": "xterm-256color", "htok": tok}).encode()
        p.stdin.write(pipe_frame(1, hello))
        p.stdin.flush()
        wait(lambda: att_re(tok).search(out()) is not None, 20, "hattach over the pipe")
        info = unhex(att_re(tok).search(out()).group(1))
        check(info.get("created") is True, f"S24 the pipe lane created the session: {info}")
        p.stdin.write(pipe_frame(2, b"echo PIPE$((6*7))\r"))
        p.stdin.flush()
        wait(lambda: b"PIPE42" in out(), 20, "PIPE42")
        check(True, "S24 a command runs over the pipe lane")
        p.stdin.write(pipe_frame(2, b"exit 9\r"))
        p.stdin.flush()
        wait(lambda: any(f[0] == 5 for f in frames), 20, "EXIT")
        code = json.loads([f[1] for f in frames if f[0] == 5][0]).get("code")
        check(code == 9, f"S24 the exit arrives as an EXIT frame with its code: {code}")
    except TimeoutError as e:
        check(False, f"S24 pipe lane: timed out waiting for {e}")
    finally:
        p.kill()
        rsh(f"{BIN} kill --id {sid}")


def s25_fresh_flag_ignored():
    """Round 2 (A2): `--fresh` (what an older Pulse sends) no longer ends the
    session that holds the id — a client cannot prove it owns it. It
    reattaches the same shell."""
    L = Local("a0000000-0000-0000-0000-000000000029")
    L.connect()
    L.wait_text("$ ")
    L.send("echo FR1=$$\r")
    L.wait_text("FR1=")
    p1 = re.search(r"FR1=(\d+)", L.text()).group(1)
    L.kill()
    L.extra = " --fresh"
    L.connect()
    L.send("echo FR2=$$\r")
    L.wait_text("FR2=")
    p2 = re.search(r"FR2=(\d+)", L.text()).group(1)
    check(L.info.get("created") is False and p1 == p2, f"S25 --fresh did not end the held session ({p1} == {p2}, created={L.info.get('created')})")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s26_attach_inside_a_long_string():
    """Round 2 (N6/Opus-B N2): a client attaches while a long string is
    still arriving (the attach gives up waiting for ground): the rest of
    that string reaches it as a string — never as text — and its screen is
    the holder's."""
    L = Local("a0000000-0000-0000-0000-00000000002a")
    L.connect()
    L.wait_text("$ ")
    L.send("printf '\\033]0;'; sleep 3; head -c 2000000 /dev/zero | tr '\\0' x; printf '\\007'; echo; echo IN$((5+5))SIDE\r")
    time.sleep(1.0)  # the string is open; its body has not started
    L.kill()
    L.connect()
    L.wait_text("IN10SIDE", 40)
    time.sleep(0.5)
    check("xxxx" not in render(L.journal(), 120, 35), "S26 the rest of an open string never renders as text after an attach")
    check(render(L.journal(), 120, 35, True).rstrip() == L.screen().rstrip(), "S26 local screen == holder mirror")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s27_first_attach_inside_an_open_string():
    """Round 3/5/6 (R3-2): the CREATING attach gets the raw stream — which
    already ends inside a string the shell opened. The premise is PROVED,
    not timed: the shell opens the string and then waits for a go-file the
    test creates only AFTER it saw the creator's hattach (the snapshot) —
    so at the snapshot the string was open (asserted: the opener is in the
    stream, its remainder is not). The string is never opened a second
    time, its remainder never renders as text, and the screens agree."""
    if not HOLD_BIN_NEXT:
        check(False, "S27 needs HOLD_BIN_NEXT (test-faults build)")
        return
    nsha, nbin = upload_bin(HOLD_BIN_NEXT)
    sid = "a0000000-0000-0000-0000-00000000002b"
    rsh(f"{BIN} kill --id {sid} >/dev/null 2>&1; rm -f /tmp/s27.go")
    L = Local(sid)
    # The creator's attach request is held back, so the shell has opened
    # the string by the time the snapshot is taken.
    L.env = "PULSE_HOLD_TEST_HELLO_DELAY_MS=1500 "
    L.cmd = ("sh -c \"printf '\\033]0;'; while [ ! -e /tmp/s27.go ]; do sleep 0.05; done; "
             "printf 'TI%sTLE\\007' x; echo; echo AFT$((3+4))ER; exec bash -l\"")
    L.connect(bin_=nbin)
    # The snapshot was taken (hattach seen); the shell cannot have closed the
    # string yet (it waits for the go-file) — assert what the stream shows.
    L.wait(lambda: b"\x1b]0;" in L.journal(), 20, "the opener in the creator's stream")
    check(b"TIxTLE" not in L.journal(), "S27 premise: at the snapshot the string was still open")
    rsh("touch /tmp/s27.go")
    L.wait_text("AFT7ER", 30)
    j = L.journal()
    first = j.find(b"\x1b]0;")
    check(first >= 0 and first < j.find(b"TIxTLE"), "S27 the creator's stream starts inside the open string")
    # Every string opener before the remainder (the holder's own verbs
    # aside): the shell's one — never a second (a reopen of a string the raw
    # stream already carries is `ESC ]` alone).
    head = j[:j.find(b"TIxTLE")]
    openers = [m.start() for m in re.finditer(rb"\x1b\]", head) if not head[m.end():].startswith(b"7717;")]
    check(len(openers) == 1, f"S27 the open string was opened {len(openers)} times in the creator's stream")
    check("TIxTLE" not in render(j, 120, 35), "S27 the rest of the open string never renders as text")
    L.wait_text("$ ", 20)
    L.wait(lambda: render(L.journal(), 120, 35, True).rstrip() == L.screen().rstrip(), 15, "S27 local screen == holder mirror")
    check(True, "S27 local screen == holder mirror")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")
    rsh("rm -f /tmp/s27.go")


def s28_peer_label_is_bounded():
    """Round 3 (F5): who took a session over is shown verbatim — bounded,
    however long the client's SSH_CONNECTION says it is."""
    sid = "a0000000-0000-0000-0000-00000000002e"
    rsh(f"{BIN} kill --id {sid} >/dev/null 2>&1")  # a leftover of an earlier run
    A = Local(sid)
    A.connect()
    A.wait_text("$ ")
    B = Local(sid)
    B.secret = A.secret
    B.env = "SSH_CONNECTION=" + "a" * 300 + "\\ 1\\ 2\\ 3 "
    B.connect()
    B.send("echo B$((1+1))X\r")
    B.wait_text("B2X", 30)
    A.wait(lambda: A.proc.poll() is not None, 20, "A kicked")
    log_txt = rsh(f"cat $HOME/.pulse/run/*/{sid}.log 2>/dev/null || cat $HOME/.pulse/run/{sid}.log")
    line = next((l for l in log_txt.splitlines() if "takes over" in l), "")
    check(line != "" and "a" * 65 not in line and "a" * 64 in line, f"S28 the peer label is bounded to 64 characters: {line[:200]!r}")
    B.send("exit\r")
    B.wait(lambda: B.proc.poll() is not None, 15, "exit")


def s29_screen_needs_a_live_session():
    """Round 3/5 (F5): `screen` follows a session to ANOTHER build only when
    that session's holder is live. A marker "build" (a script whose sha the
    sidecar names, installed and hash-verified like a real one) records any
    execution. Stale sidecar (no socket): never executed. Control: a LIVE
    socket at the session's path — then it is (so the marker can see it)."""
    sid = "a0000000-0000-0000-0000-00000000002f"
    marker = "/tmp/s29.marker"
    script = "#!/bin/sh\necho ran > " + marker + "\nexit 7\n"
    import hashlib
    sha = hashlib.sha256(script.encode()).hexdigest()
    run = rsh("ls -d $HOME/.pulse/run/*/ | head -1").strip()
    boot = rsh("cat /proc/sys/kernel/random/boot_id").strip()
    rsh(f"rm -f {marker}; d=$HOME/.pulse/rt/{sha[:12]}; mkdir -p $d && chmod 700 $d && cat > $d/pulse-hold && chmod 700 $d/pulse-hold", stdin=script.encode())
    rsh("nohup sleep 120 >/dev/null 2>&1 & echo $! > /tmp/s29.pid")
    pid = rsh("cat /tmp/s29.pid").strip()
    rsh(f"rm -f {run}{sid}.sock; printf '%s' '{{\"pid\":{pid},\"proto\":2,\"build\":\"{sha}\",\"boot\":\"{boot}\"}}' > {run}{sid}.json")
    out = rsh(f"echo 00 | {BIN} screen --id {sid}; echo rc=$?; ls {marker} 2>/dev/null || echo no-marker")
    check("no-marker" in out, f"S29 a stale sidecar's build is never executed: {out.strip()[:200]!r}")
    # Control: a live socket at the session's path (not a holder).
    rsh(f"nohup python3 -c \"import socket,time;s=socket.socket(socket.AF_UNIX);s.bind('{run}{sid}.sock');s.listen(4);time.sleep(30)\" >/dev/null 2>&1 & sleep 1")
    out = rsh(f"echo 00 | {BIN} screen --id {sid}; echo rc=$?; cat {marker} 2>/dev/null || echo no-marker")
    check("ran" in out, f"S29 control: with a live socket the named build IS followed: {out.strip()[:200]!r}")
    rsh(f"pkill -f 's29.sock' ; kill {pid}; rm -f {run}{sid}.json {run}{sid}.sock {marker}; rm -rf $HOME/.pulse/rt/{sha[:12]}")


def s30_log_only_after_bind():
    """Round 3/5/6 (F5): a session's log appears only once the session
    ANSWERS (a gc seeing the log must find a live session behind it). A
    watcher on the host — announced ready BEFORE the session is created, so
    it sees the log's very first appearance — connects to the socket at that
    moment (it must accept; the log never exists without its socket), then
    asks the holder itself (`ls`, an application-level exchange over the
    socket, once the sidecar `ls` enumerates exists): the session must be
    listed live — not stale, not unreachable, not unknown."""
    sid = "a0000000-0000-0000-0000-000000000030"
    rsh(f"{BIN} kill --id {sid} >/dev/null 2>&1")
    run = rsh("ls -d $HOME/.pulse/run/*/ | head -1").strip()
    # An earlier run's log is not this session's first appearance.
    rsh(f"rm -f {run}{sid}.log {run}{sid}.log.1")
    watch = ("python3 -u - <<'EOF'\n"
             "import os,socket,subprocess,json,time\n"
             f"log='{run}{sid}.log'; sock='{run}{sid}.sock'\n"
             "print('watch-ready', flush=True)\n"
             "t=time.time(); res='timeout'\n"
             "while time.time()-t<30:\n"
             "    if os.path.exists(log):\n"
             "        if not os.path.exists(sock): res='log-before-socket'; break\n"
             "        c=socket.socket(socket.AF_UNIX)\n"
             "        try:\n"
             "            c.connect(sock); res='answered'\n"
             "        except OSError as e:\n"
             "            res='no-answer:'+str(e)\n"
             "        break\n"
             "app='none'\n"
             "if res=='answered':\n"
             "    t=time.time()\n"
             "    while time.time()-t<10:\n"
             f"        out=subprocess.run([os.path.expandvars('{BIN}'),'ls'],capture_output=True,text=True).stdout\n"
             "        rows=[json.loads(l) for l in out.splitlines() if l.startswith('{')]\n"
             f"        me=[r for r in rows if r.get('id')=='{sid}']\n"
             "        if me:\n"
             "            app='live' if not any(r.get(k) for r in me for k in ('stale','unreachable','unknown')) else 'not-live:'+json.dumps(me)\n"
             "            break\n"
             "print('watch='+res+' app='+app, flush=True)\n"
             "EOF\n")
    p = subprocess.Popen(["ssh", "-o", "BatchMode=yes", *SSH_ARGS, watch], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    ready = p.stdout.readline().decode(errors="replace")
    check("watch-ready" in ready, f"S30 premise: the watcher runs before the session exists: {ready.strip()!r}")
    L = Local(sid)
    L.connect()
    L.wait_text("$ ")
    out = p.stdout.read().decode(errors="replace")
    p.wait(timeout=40)
    check("watch=answered" in out, f"S30 at its log's first appearance the socket accepts: {out.strip()!r}")
    check("app=live" in out, f"S30 the holder answers for the session (ls lists it live, no stale/unreachable/unknown): {out.strip()!r}")
    L.send("exit\r")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s31_physical_home_survives_an_alias_swap():
    """Round 5/6 (G6, J13): the REAL holder runs every operation on the
    physical runtime root Pulse validated (PULSE_HOME) — not on the logical
    $HOME, whose alias may be re-pointed. A session created through an alias
    is still found (ls, kill) after the alias moves elsewhere. A PULSE_HOME
    that is not physical is REFUSED (rc 4, said so) — checked while the alias
    still resolves to the real home, where skipping the check would succeed.
    Neither the held shell nor the fallback shell inherits PULSE_HOME."""
    sid = "a0000000-0000-0000-0000-000000000031"
    rsh("rm -rf /tmp/s31; mkdir -p /tmp/s31/p/home /tmp/s31/q/home; ln -s /tmp/s31/p /tmp/s31/alias; chmod 700 /tmp/s31/p/home /tmp/s31/q/home")
    env = "HOME=/tmp/s31/alias/home PULSE_HOME=/tmp/s31/p/home "
    L = Local(sid)
    L.env = env
    L.connect()
    L.wait_text("$ ")
    # J13: the held shell never inherits the holder's plumbing.
    L.send("echo PH=${PULSE_HOME:-none}\r")
    L.wait_text("PH=none", 10)
    check("PH=/" not in L.text(), "S31 the held shell has no PULSE_HOME")
    # Premise of the refusal check: through the alias (still pointing at the
    # real home) the session IS reachable — skipping the check would list it.
    plain = rsh(f"HOME=/tmp/s31/alias/home PULSE_HOME=/tmp/s31/p/home {BIN} ls")
    check(sid in plain, "S31 premise: the session is listed through the physical root")
    bad = rsh(f"HOME=/tmp/s31/alias/home PULSE_HOME=/tmp/s31/alias/home {BIN} ls 2>&1; echo rc=$?")
    check("rc=4" in bad and "not a physical path" in bad and sid not in bad,
          f"S31 a PULSE_HOME that is not physical is refused (alias still resolving to the real home): {bad.strip()[:200]!r}")
    # The fallback shell (the holder refused) gets no PULSE_HOME either.
    F = Local("a0000000-0000-0000-0000-000000000032")
    F.env = "HOME=/tmp/s31/alias/home PULSE_HOME=/tmp/s31/alias/home "
    F.cmd = "sh -c 'echo FB=${PULSE_HOME:-none}; sleep 2'"
    F.connect(expect=False)
    # No hattach (the holder refused): the fallback's output is the raw stream.
    F.wait(lambda: b"FB=" in F.stream, 20, "the fallback shell's output")
    fb = bytes(F.stream).decode(errors="replace")
    check("FB=none" in fb, f"S31 the fallback shell has no PULSE_HOME: {fb[-200:]!r}")
    F.wait(lambda: F.proc.poll() is not None, 15, "fallback exit")
    # The alias is re-pointed (as its owner could at any time).
    rsh("ln -sfn /tmp/s31/q /tmp/s31/alias")
    ls = rsh(f"{env}{BIN} ls")
    check(sid in ls, f"S31 the session is found on the physical root after the alias moved: {ls.strip()[:200]!r}")
    stray = rsh("ls -A /tmp/s31/q/home 2>/dev/null; echo end")
    check(stray.strip() == "end", f"S31 nothing was created through the re-pointed alias: {stray.strip()!r}")
    out = rsh(f"{env}{BIN} kill --id {sid}")
    check(f"killed {sid}" in out, f"S31 kill reaches it through the physical root: {out.strip()!r}")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")
    rsh("rm -rf /tmp/s31")


def s32_an_unchecked_session_is_never_gone():
    """Round 7 (K10): a LIVE session whose socket cannot be connected to
    (mode 000 — EACCES for its non-root owner) or whose sidecar cannot be
    read is never taken for gone: `ls` says unknown + incomplete (not stale,
    not skew), `gc` (every attach runs it) removes none of its files, `kill`
    is an error (not "absent"). Control: with the modes restored, `kill`
    reaches it."""
    sid = "a0000000-0000-0000-0000-000000000033"
    rsh(f"{BIN} kill --id {sid} >/dev/null 2>&1")
    L = Local(sid)
    L.connect()
    L.wait_text("$ ")
    run = rsh("ls -d $HOME/.pulse/run/*/ | head -1").strip()
    files = f"{run}{sid}.json {run}{sid}.sock {run}{sid}.lock"
    for what, target in (("socket", f"{run}{sid}.sock"), ("sidecar", f"{run}{sid}.json")):
        mode = rsh(f"stat -c %a {target}").strip()
        rsh(f"chmod 000 {target}")
        ls = rsh(f"{BIN} ls")
        rows = [json.loads(x) for x in ls.splitlines() if x.startswith("{")]
        mine = [r for r in rows if r.get("id") == sid]
        check(mine and mine[0].get("unknown") is True and not mine[0].get("stale") and not mine[0].get("skew"),
              f"S32 ({what} unreadable) ls reports the session unknown: {mine!r}")
        check(any("incomplete" in r for r in rows), f"S32 ({what} unreadable) the listing says it is incomplete: {ls.strip()[-200:]!r}")
        rsh(f"{BIN} gc >/dev/null 2>&1")
        left = rsh(f"ls {files} 2>&1 | wc -l; ls {files} 2>&1 | grep -c 'No such' || true").split()
        check(left and left[-1] == "0", f"S32 ({what} unreadable) gc removed none of its files: {left!r}")
        out = rsh(f"{BIN} kill --id {sid}; echo rc=$?")
        check(f"absent {sid}" not in out and "rc=3" in out, f"S32 ({what} unreadable) kill is an error, never absent: {out.strip()!r}")
        rsh(f"chmod {mode} {target}")
        check(L.proc.poll() is None, f"S32 ({what} unreadable) the attach client is still connected")
    out = rsh(f"{BIN} kill --id {sid}")
    check(f"killed {sid}" in out, f"S32 control: with the modes restored kill reaches it: {out.strip()!r}")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")


def s33_a_running_build_is_held():
    """Round 10 (Astra 9): a build that a session's processes RUN is never
    collected, whatever its dates: every process running a build holds it
    (`.lock` in its directory, shared) from the attach's first step to the
    holder's end, and gc removes a build only under that lock, exclusive.
    The build here sits in a directory its content hash does not name (its
    holder's sidecar names the hash's directory), so ONLY the hold protects
    it. The attach marks it used before anything else. Control: once the
    session has ended (no process runs it), the same build is collected."""
    rt = "$HOME/.pulse/rt"
    b = "555555555555"
    sid = "a0000000-0000-0000-0000-000000000034"
    rsh(f"{BIN} kill --id {sid} >/dev/null 2>&1")
    # R11 (A5): restored whatever happens below.
    on_cleanup(f"{BIN} kill --id {sid} >/dev/null 2>&1; rm -rf {rt}/{b} {rt}/666666666666 {rt}/777777777777")
    rsh_ok(f"rm -rf {rt}/{b} {rt}/666666666666 {rt}/777777777777 && mkdir -p {rt}/{b} && cp {BIN} {rt}/{b}/pulse-hold && "
           f"chmod 700 {rt}/{b} {rt}/{b}/pulse-hold && touch -d '2020-01-01' {rt}/{b}/pulse-hold")
    L = Local(sid)
    L.connect(bin_=f"{rt}/{b}/pulse-hold")
    L.wait_text("$ ")
    age = int(rsh_ok(f"echo $(( $(date +%s) - $(stat -c %Y {rt}/{b}/pulse-hold) ))").strip())
    check(age < 600, f"S33 the attach marked its own build used ({age}s ago)")
    # Dated old again (its directory too); a NEWER unreferenced build (kept
    # as the newest other, so that is not what protects it) and an OLDER
    # aged one (collected: gc did collect builds).
    rsh_ok(f"touch -d '2020-01-01' {rt}/{b}/pulse-hold {rt}/{b} && "
           f"for x in 666666666666 777777777777; do mkdir -p {rt}/$x && cp {BIN} {rt}/$x/pulse-hold || exit 1; done && "
           f"touch -d '2021-01-01' {rt}/666666666666/pulse-hold {rt}/666666666666 && "
           f"touch -d '2019-01-01' {rt}/777777777777/pulse-hold {rt}/777777777777")
    out = rsh_ok(f"{BIN} gc && (test -f {rt}/{b}/pulse-hold && echo HELD-PRESENT; test -e {rt}/777777777777 || echo AGED-GONE)")
    check("gc: no build collected" not in out and "AGED-GONE" in out, f"S33 premise: gc collected builds at all: {out.strip()!r}")
    check(f"gc: kept {b}: in use" in out and "HELD-PRESENT" in out,
          f"S33 a build a live session runs is kept — only its hold protects it: {out.strip()!r}")
    # Control: the session ends; once no process runs the build (polled:
    # the client and the holder both run from its path), it is collected.
    k = rsh_ok(f"{BIN} kill --id {sid}")
    check(f"killed {sid}" in k, f"S33 premise: the session was killed: {k.strip()!r}")
    L.wait(lambda: L.proc.poll() is not None, 15, "exit")
    gone = rsh_ok(f"i=0; while [ $i -lt 400 ] && pgrep -f '[5]55555555555/pulse-hold' >/dev/null; do sleep 0.05; i=$((i+1)); done; "
                  f"pgrep -f '[5]55555555555/pulse-hold' >/dev/null && echo RUNNING || echo NONE").strip()
    check(gone == "NONE", "S33 premise: no process runs the build any more")
    out = rsh_ok(f"touch -d '2020-01-01' {rt}/{b} && {BIN} gc && (test -e {rt}/{b} || echo HELD-GONE)")
    check(f"gc: collected {b}" in out and "HELD-GONE" in out, f"S33 control: no longer held, the same build is collected: {out.strip()!r}")
    rsh_ok(f"rm -rf {rt}/{b} {rt}/666666666666 {rt}/777777777777")


HAUTH_ALL = re.compile(rb"\x1b\]7717;([0-9a-z]+);hauth;([0-9a-f]*)\x07")


def s34_auth_read_owns_the_tty():
    """Round 11 (A3, Astra 3): the attach client's read for the secret owns
    its tty until Pulse says which — the credential or the refusal of THIS
    read — and a plain shell never gets a tty a credential can still be
    typed into. Pulse is played here and PAUSED: it answers nothing until the
    real reader's own wait is over (the barrier: its close notice,
    `hauth {"closed":1}`). The session's command, and so the plain-shell
    fallback's, is a RECORDER: a raw tty, every byte it receives into a file
    named for where it runs (the holder's shell or `plain`).
      A: the credential typed late (after the close notice) is still the
         reader's — the session attaches; the fallback never runs.
      B: the refusal ends the read: the fallback runs, and every byte it
         receives is exactly what was typed after it — nothing of Pulse's.
      C: Pulse silent: the reader ENDS the connection (exit 6), no shell.
    (R10 exec'd the plain shell when its 20 s were up: a late credential
    landed in it.)"""
    rec_cmd = ("sh -c 'stty raw -echo; echo FB-$((40+2))-${PULSE_HOLD_ID:-plain}-ready; "
               "exec cat > /tmp/s34-${PULSE_HOLD_ID:-plain}.bytes'")
    plain = "/tmp/s34-plain.bytes"

    def notices(L):
        out = []
        for m in HAUTH_ALL.finditer(bytes(L.stream)):
            try:
                j = json.loads(bytes.fromhex(m.group(2).decode()).decode() or "{}")
            except ValueError:
                j = {}
            out.append((m.group(1).decode(), j))
        return out

    def closed(L):
        return any(n == L.nonce and j.get("closed") == 1 for n, j in notices(L))

    def fb_ran(L):
        return b"FB-42-plain-ready" in bytes(L.stream)

    def start(sid):
        rsh(f"{BIN} kill --id {sid} >/dev/null 2>&1; rm -f {plain}")
        on_cleanup(f"{BIN} kill --id {sid} >/dev/null 2>&1; rm -f {plain} /tmp/s34-{sid}.bytes")
        L = Local(sid)
        L.answer_auth = False
        L.cmd = rec_cmd
        L.connect(expect=False)
        on_cleanup_fn(L.kill)
        L.wait(lambda: any(n == L.nonce for n, _ in notices(L)), 20, "S34 the reader asks (hauth)", proc_must_live=True)
        first = [j for n, j in notices(L) if n == L.nonce][0]
        check(first.get("ack") == 1, f"S34 the reader announces the refusal handshake (ack): {first}")
        # The barrier: the reader's own wait is over — or (a regression)
        # the plain shell started instead.
        L.wait(lambda: closed(L) or fb_ran(L) or L.proc.poll() is not None, 40, "S34 the reader's wait ends")
        return L

    # A: the credential, late.
    A = start("a0000000-0000-0000-0000-000000000341")
    check(closed(A) and not fb_ran(A), f"S34A the reader said its wait was over and still holds the tty (closed {closed(A)}, plain shell {fb_ran(A)})")
    # (Another read's refusal first, in the same write: it frees nothing —
    # only this read's nonce ends it.)
    A.send(b"PULSE-NOAUTH:ffffffff\x15PULSE-SECRET:" + A.use_secret.hex().encode() + b":" + A.tok.encode() + SECRET_TRAILER)
    try:
        A.wait(lambda: A.cut or fb_ran(A), 20, "S34A hattach")
    except (TimeoutError, RuntimeError):
        pass
    got = rsh(f"cat {plain} 2>/dev/null | od -An -c | head -c 400").strip()
    check(A.cut and A.info.get("created") is True and not fb_ran(A) and got == "",
          f"S34A a late credential is the reader's: the session attached, no plain shell, nothing reached one (attached {A.cut}, fallback bytes {got!r})")

    # B: the refusal.
    B = start("a0000000-0000-0000-0000-000000000342")
    check(closed(B) and not fb_ran(B), "S34B premise: the reader's wait is over, the tty still its own")
    B.send(f"typed-while-waiting PULSE-NOAUTH:ffff\x15".encode())
    B.send(f"PULSE-NOAUTH:{B.nonce}\x15".encode())
    B.wait(lambda: fb_ran(B), 20, "S34B the fallback runs after the refusal", proc_must_live=True)
    B.send(b"AFTER-REFUSAL\r")
    seen = ""
    t0 = time.time()
    while time.time() - t0 < 10 and "AFTER-REFUSAL" not in seen:
        seen = rsh(f"cat {plain} 2>/dev/null")
    check(seen == "AFTER-REFUSAL\r", f"S34B every byte the fallback received is what was typed after the refusal: {seen!r}")
    B.kill()

    # C: Pulse silent.
    C = start("a0000000-0000-0000-0000-000000000343")
    check(closed(C) and not fb_ran(C), "S34C premise: the reader's wait is over, the tty still its own")
    C.wait(lambda: C.proc.poll() is not None, 40, "S34C the reader ends")
    C.drain_pumps(5)
    tail = bytes(C.stream).decode(errors="replace")
    check(C.proc.returncode == 6 and not fb_ran(C) and "ending this connection" in tail,
          f"S34C with neither the credential nor a refusal the connection ENDS (rc {C.proc.returncode}), no plain shell: {tail.strip()[-200:]!r}")
    got = rsh(f"test -e {plain} && echo EXISTS || echo NONE").strip()
    check(got == "NONE", "S34C no plain shell ever ran")


def s35_refusal_edges():
    """Round 12 (A1, A2; Astra 1 and medium), with the REAL reader and the
    raw-tty RECORDER of S34 as the session's command (so as its fallback):
      D: Pulse's refusal and the user's next keystrokes arrive in ONE write:
         the reader takes the refusal only; every byte behind it reaches the
         fallback — and nothing else does (R11 read 4 KiB: they were lost).
      E: an ATTACH-ONLY client (no `--create`; a typed promotion's
         reattach, whose rc may carry a live shell's token) refused by
         Pulse: it ends (rc 8), runs NO shell, and removes its rc (`TC_RC`).
      F: an attach-only client the HOLDER refuses (a live session, the wrong
         secret): rc 8, no shell. (S6 is the creating client's control: it
         degrades to a plain shell.)"""
    rec_cmd = ("sh -c 'stty raw -echo; echo FB-$((40+2))-${PULSE_HOLD_ID:-plain}-ready; "
               "exec cat > /tmp/s35-${PULSE_HOLD_ID:-plain}.bytes'")
    plain = "/tmp/s35-plain.bytes"
    rcf = "/tmp/s35-rc"

    def fb_ran(L):
        return b"FB-42-plain-ready" in bytes(L.stream)

    def asked(L):
        return any(m.group(1).decode() == L.nonce for m in HAUTH_ALL.finditer(bytes(L.stream)))

    def start(sid, create=True, answer=False, env=""):
        rsh(f"rm -f {plain} {rcf}")
        on_cleanup(f"{BIN} kill --id {sid} >/dev/null 2>&1; rm -f {plain} {rcf} /tmp/s35-{sid}.bytes")
        L = Local(sid)
        L.answer_auth = answer
        L.cmd = rec_cmd
        L.create = create
        L.env = env
        L.connect(expect=False)
        on_cleanup_fn(L.kill)
        L.wait(lambda: asked(L), 20, "S35 the reader asks (hauth)", proc_must_live=True)
        return L

    def ended(L, what):
        L.wait(lambda: L.proc.poll() is not None or fb_ran(L), 30, what)
        L.drain_pumps(5)
        return bytes(L.stream).decode(errors="replace")

    # D: the refusal coalesced with the next keystrokes.
    D = start("a0000000-0000-0000-0000-000000000351")
    D.send(f"PULSE-NOAUTH:{D.nonce}\x15AFTER-REFUSAL\r".encode())
    D.wait(lambda: fb_ran(D), 20, "S35D the fallback runs after the refusal", proc_must_live=True)
    seen = ""
    t0 = time.time()
    while time.time() - t0 < 10 and "AFTER-REFUSAL" not in seen:
        seen = rsh(f"cat {plain} 2>/dev/null")
    check(seen == "AFTER-REFUSAL\r", f"S35D the keystrokes written WITH the refusal reach the fallback, exactly: {seen!r}")
    D.kill()

    # E: attach-only, Pulse refuses.
    rsh_ok(f"rm -f {plain}")
    E = start("a0000000-0000-0000-0000-000000000352", create=False, env=f"TC_RC={rcf} ")
    rsh_ok(f"echo '__TC_TOK=live' > {rcf}")
    E.send(f"PULSE-NOAUTH:{E.nonce}\x15AFTER\r".encode())
    tail = ended(E, "S35E the attach-only client ends")
    got = rsh(f"test -e {plain} && echo RAN || echo NONE; test -e {rcf} && echo RC-LEFT || echo RC-GONE").split()
    check(E.proc.returncode == 8 and not fb_ran(E) and "only reattaches" in tail and got == ["NONE", "RC-GONE"],
          f"S35E an attach-only client Pulse refused runs no shell (rc {E.proc.returncode}, {got}): {tail.strip()[-200:]!r}")

    # F: attach-only, the holder refuses (a live session, the wrong secret).
    sid = "a0000000-0000-0000-0000-000000000353"
    live = Local(sid)
    rsh(f"{BIN} kill --id {sid} >/dev/null 2>&1")
    on_cleanup(f"{BIN} kill --id {sid} >/dev/null 2>&1")
    live.connect()
    live.kill()
    check(sid in rsh(f"{BIN} ls"), "S35F premise: the session lives on detached")
    F = start(sid, create=False, answer=True)
    tail = ended(F, "S35F the attach-only client ends")
    check(F.proc.returncode == 8 and not fb_ran(F) and "holder refused" in tail and F.info is None,
          f"S35F an attach-only client the holder refused runs no shell (rc {F.proc.returncode}): {tail.strip()[-200:]!r}")
    check(sid in rsh(f"{BIN} ls"), "S35F the live session is untouched")


def h0_harness_self():
    """R11 (A5, Astra): the harness's exit diagnosis establishes whether each
    output pump reached EOF, within ONE bounded deadline — an undrained pump
    is named, never assumed drained. (Local only; no rig.)"""
    L = Local("h0000000-0000-0000-0000-000000000000")
    stall = threading.Event()
    L.pumps = [threading.Thread(target=stall.wait, daemon=True), threading.Thread(target=lambda: None, daemon=True)]
    for t in L.pumps:
        t.start()
    t0 = time.time()
    und = L.drain_pumps(0.3)
    took = time.time() - t0
    stall.set()
    check(und == ["stdout"] and took < 2, f"H0 an output pump that never reached EOF is named, within the bound ({und}, {took:.2f}s)")
    check(L.drain_pumps(5) == [], "H0 control: drained pumps name nothing")


SCEN = {"h0": h0_harness_self, "s1": s1_seam, "s2": s2_tui_powerloss, "s3": s3_bytes, "s5": s5_dsr, "s5b": s5b_one_responder, "s10": s10_halfopen_query, "s11": s11_agent_socket, "s6": s6_security,
        "s7": s7_ink, "s8": s8_flood, "s9": s9_skew, "s12": s12_stale_sidecar, "s13": s13_osc_flood, "s14": s14_query_then_disconnect, "s15": s15_faults,
        "s16": s16_machines_and_ctl, "s17": s17_query_matching, "s18": s18_idle_mark_after_reattach,
        "s19": s19_long_string_attached, "s20": s20_typeahead_before_secret, "s21": s21_reopened_tty,
        "s22": s22_exit_behind_backlog, "s23": s23_gc_races, "s24": s24_pipe_lane, "s25": s25_fresh_flag_ignored,
        "s26": s26_attach_inside_a_long_string, "s27": s27_first_attach_inside_an_open_string,
        "s28": s28_peer_label_is_bounded, "s29": s29_screen_needs_a_live_session, "s30": s30_log_only_after_bind,
        "s31": s31_physical_home_survives_an_alias_swap,
        "s32": s32_an_unchecked_session_is_never_gone,
        "s33": s33_a_running_build_is_held,
        "s34": s34_auth_read_owns_the_tty,
        "s35": s35_refusal_edges,
        "s36": s36_reattach_mid_flood,
        "exit": exit_kill}

# CI runs the scenarios in shards, each on its own runner against its own
# sshd container (`harness.py --shard k/n`). A scenario named here runs in
# that shard; every other one (any scenario added later included) runs in
# shard 0. Balanced on the CI wall times (s34 alone is ~80s).
SHARD_OF = {"s34": 1,
            "s36": 2, "s2": 2, "s1": 2, "s5": 2, "s10": 2,
            "s7": 3, "s8": 3, "s17": 3, "s32": 3, "s14": 3}


def shard_names(spec):
    k, n = (int(x) for x in spec.split("/"))
    bad = [f"{s}->{i}" for s, i in SHARD_OF.items() if s not in SCEN or not 0 <= i < n]
    if not 0 <= k < n or bad:
        sys.exit(f"--shard {spec}: out of range, or SHARD_OF names an unknown scenario or a shard outside 0..{n - 1}: {bad}")
    return [s for s in SCEN if SHARD_OF.get(s, 0) == k]


if __name__ == "__main__":
    # `harness.py` runs every scenario in order; `harness.py s1 s2 ...` those;
    # `harness.py --shard k/n` the scenarios of shard k (SHARD_OF).
    args = sys.argv[1:]
    names = shard_names(args[1]) if args[:1] == ["--shard"] and len(args) == 2 else (args or list(SCEN))
    unknown = [n for n in names if n not in SCEN]
    if unknown:
        sys.exit(f"unknown scenario(s): {' '.join(unknown)}")
    log("scenarios: " + " ".join(names))
    upload()
    for n in names:
        log(f"===== {n} =====")
        try:
            SCEN[n]()
        except Exception as e:  # noqa: BLE001
            check(False, f"{n} raised {type(e).__name__}: {e}")
        finally:
            run_cleanups()
        if n != "h0":
            rig_intact(n)
    log("remote state:\n" + rsh(f"{BIN} ls; ls -la $HOME/.pulse/run/*"))
    log(f"{len(FAILS)} failure(s)" + (": " + "; ".join(FAILS) if FAILS else ""))
    sys.exit(1 if FAILS else 0)
