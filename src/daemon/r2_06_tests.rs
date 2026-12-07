//! Polish round 2, section 06: daemon lifecycle and IPC. Each test drives
//! the production connection path (`handle_client` over a real loopback
//! TCP connection) and observes what the PEER sees: a connection the
//! daemon gives up on must CLOSE, so the peer learns it at once.

use super::lockorder_tests::test_core;
use super::*;
use crate::protocol::{CtlBody, CtlRequest, CtlTokenInfo, SCOPE_READ};
use std::thread::JoinHandle;

/// The daemon side of one connection, run exactly as the accept loop runs
/// it (inside `catch_unwind`); the client end, connected.
fn serve_one(core: &Arc<Core>) -> (TcpStream, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let c2 = core.clone();
    let served = std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let _ = catch_unwind(AssertUnwindSafe(move || handle_client(c2, stream, "TOK")));
        }
    });
    let s = TcpStream::connect(addr).expect("connect");
    (s, served)
}

fn send(s: &mut TcpStream, msg: &C2D) {
    let f = frame_bytes(msg).expect("frame");
    s.write_all(&f).expect("send");
}

/// What the peer finds when it reads on: the daemon closed the connection
/// (`Ok(frames read before the close)`), or it is still open and silent
/// after `quiet` (`Err`).
fn read_until_closed(s: &mut TcpStream, quiet: Duration) -> Result<usize, String> {
    s.set_read_timeout(Some(quiet)).expect("timeout");
    let mut n = 0usize;
    loop {
        match read_frame::<_, D2C>(s) {
            Ok(_) => n += 1,
            Err(e) => {
                let kind = e.downcast_ref::<std::io::Error>().map(|io| io.kind());
                return match kind {
                    Some(std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                        Err(format!("still open and silent after {quiet:?} ({n} frames read)"))
                    }
                    _ => Ok(n),
                };
            }
        }
    }
}

fn wait_for(what: &str, within: Duration, mut ok: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !ok() {
        assert!(t0.elapsed() < within, "{what}: not within {within:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn join_within(h: JoinHandle<()>, within: Duration) {
    let t0 = Instant::now();
    while !h.is_finished() {
        assert!(t0.elapsed() < within, "the connection's daemon thread did not end within {within:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = h.join();
}

fn gui_hello(s: &mut TcpStream) {
    send(s, &C2D::Hello2 { token: "TOK".into(), proto: crate::protocol::PROTO });
    s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    match read_frame::<_, D2C>(s).expect("the connect-time Snapshot") {
        D2C::Snapshot { .. } => {}
        other => panic!("unexpected first frame {other:?}"),
    }
}

/// A request handler that PANICS (caught by the accept loop's
/// `catch_unwind`) ends its connection: the peer sees it close, and the
/// client is no longer listed. The cleanup used to run only after a normal
/// end of the read loop: after a panic the client stayed listed and alive,
/// its writer held the socket open and kept streaming Output and Snapshots
/// to it, and nothing ever read its requests again: a GUI that looked
/// connected while every keystroke went nowhere.
#[test]
fn a_panicking_request_handler_closes_its_connection() {
    let core = test_core();
    let (mut s, served) = serve_one(&core);
    gui_hello(&mut s);
    assert_eq!(core.clients.lock().len(), 1, "premise: the GUI is listed");
    let id = Uuid::new_v4();
    testpoint::arm_panic("handle-message", id);
    send(&mut s, &C2D::RenameTerminal { id, name: "x".into() });
    read_until_closed(&mut s, Duration::from_secs(10))
        .expect("the panicked connection must close (the GUI then reconnects and rebuilds)");
    wait_for("the client unlisted", Duration::from_secs(10), || core.clients.lock().is_empty());
    // A broadcast after it reaches no one (and finds nothing to prune).
    core.broadcast(&D2C::Pong);
    assert!(core.clients.lock().is_empty());
    drop(s);
    join_within(served, Duration::from_secs(10));
}

/// A client that falls `CLIENT_QUEUE_DEPTH` frames behind is dropped AND
/// its connection closed: once it reads again it drains what was already
/// on its way and then finds the connection closed, so it reconnects and
/// rebuilds from replay at once. It used to be muted only: the socket
/// stayed open and silent (a GUI froze until its 30s silence check, a
/// `pulse-ctl wait` for ever) while the daemon went on serving its
/// requests.
#[test]
fn a_client_that_falls_behind_is_closed_not_muted() {
    let core = test_core();
    let (mut s, served) = serve_one(&core);
    gui_hello(&mut s);
    let client = core.clients.lock()[0].clone();
    // The peer stops reading; the daemon has far more to send than the
    // socket buffers hold.
    let f = output_frame(Uuid::new_v4(), &vec![b'x'; 64 * 1024]).expect("frame");
    let mut sent = 0;
    while client.alive.load(Ordering::Relaxed) && sent < 50_000 {
        client.enqueue(&f);
        sent += 1;
    }
    assert!(!client.alive.load(Ordering::Relaxed), "premise: the client's queue overflowed ({sent} frames)");
    drop(client);
    let n = read_until_closed(&mut s, Duration::from_secs(10))
        .expect("a dropped client's connection must close, not go silent");
    assert!(n <= sent, "{n} frames read of {sent}");
    wait_for("the client unlisted", Duration::from_secs(10), || {
        core.broadcast(&D2C::Pong);
        core.clients.lock().is_empty()
    });
    drop(s);
    join_within(served, Duration::from_secs(10));
}

fn scoped_token(core: &Core, name: &str, token: &str) {
    core.ctl_tokens.lock().tokens.push(CtlTokenInfo {
        name: name.into(),
        token: token.into(),
        scope: SCOPE_READ,
        created_ms: 0,
    });
}

/// A controller over a scoped token, connected and proven served (its List
/// is answered).
fn controller(core: &Arc<Core>, token: &str) -> (TcpStream, JoinHandle<()>) {
    let (mut s, served) = serve_one(core);
    send(&mut s, &C2D::HelloCtl { token: token.into(), self_session: None });
    s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    assert!(matches!(read_frame::<_, D2C>(&mut s).expect("snapshot"), D2C::Snapshot { .. }));
    assert_served(&mut s, 7);
    (s, served)
}

fn assert_served(s: &mut TcpStream, req_id: u64) {
    send(s, &C2D::Ctl { req_id, req: CtlRequest::List });
    s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    loop {
        match read_frame::<_, D2C>(s).expect("a reply") {
            D2C::Ctl { req_id: r, body } if r == req_id => {
                assert!(matches!(body, CtlBody::Listing { .. }), "{body:?}");
                return;
            }
            _ => continue,
        }
    }
}

/// A socketless master-token controller, for issuing the token verbs.
fn master() -> Arc<ClientConn> {
    let (tx, _rx) = sync_channel(CLIENT_QUEUE_DEPTH);
    Arc::new(ClientConn {
        tx,
        attached: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        scope: SCOPE_FULL,
        self_session: None,
        proto: 0,
        sock: None,
        token: None,
    })
}

/// Revoking a scoped token (or rotating it by name) ends the live
/// connections that authenticated with it: their rights were resolved at
/// the handshake, so a revoked token used to keep working on every
/// connection opened before the revoke (an `events` subscriber, an agent's
/// persistent connection). Connections of other tokens are untouched.
#[test]
fn revoking_or_rotating_a_token_ends_its_live_connections() {
    for rotate in [false, true] {
        let core = test_core();
        let tag = Uuid::new_v4();
        let (doomed, kept) = (format!("doomed-{tag}"), format!("kept-{tag}"));
        scoped_token(&core, "agent", &doomed);
        scoped_token(&core, "other", &kept);
        let (mut a, served_a) = controller(&core, &doomed);
        let (mut b, served_b) = controller(&core, &kept);
        let req = if rotate {
            CtlRequest::TokenCreate { name: "agent".into(), scope: SCOPE_READ }
        } else {
            CtlRequest::TokenRevoke { name: "agent".into() }
        };
        core.handle_ctl(&master(), 1, req);
        read_until_closed(&mut a, Duration::from_secs(10))
            .unwrap_or_else(|e| panic!("rotate={rotate}: the revoked token's connection must end: {e}"));
        assert_served(&mut b, 8);
        drop(a);
        join_within(served_a, Duration::from_secs(10));
        drop(b);
        join_within(served_b, Duration::from_secs(10));
    }
}

/// A token revoked between a connection's handshake lookup and its listing
/// in `clients` (where the revoke's sweep looks): the connection is judged
/// again once listed, and ends before it is served (no Snapshot, no reply).
#[test]
fn a_token_revoked_while_its_connection_is_made_is_refused() {
    let core = test_core();
    // The token is a uuid string so the handshake's testpoint can name it.
    let key = Uuid::new_v4();
    let tok = key.to_string();
    scoped_token(&core, "agent", &tok);
    let (judged, go) = testpoint::pause_for("ctl-handshake-judged", key);
    let (mut s, served) = serve_one(&core);
    send(&mut s, &C2D::HelloCtl { token: tok.clone(), self_session: None });
    judged.recv_timeout(Duration::from_secs(10)).expect("premise: the handshake found the token");
    assert!(core.clients.lock().is_empty(), "premise: not listed yet (the sweep cannot see it)");
    core.handle_ctl(&master(), 1, CtlRequest::TokenRevoke { name: "agent".into() });
    go.send(()).expect("release");
    assert_eq!(
        read_until_closed(&mut s, Duration::from_secs(10)),
        Ok(0),
        "the connection ends before any frame"
    );
    wait_for("the client unlisted", Duration::from_secs(10), || core.clients.lock().is_empty());
    drop(s);
    join_within(served, Duration::from_secs(10));
    // And a controller presenting the revoked token later is refused at the
    // handshake (the pre-existing rule).
    let (mut s, served) = serve_one(&core);
    send(&mut s, &C2D::HelloCtl { token: tok, self_session: None });
    assert_eq!(read_until_closed(&mut s, Duration::from_secs(10)), Ok(0), "refused before any frame");
    drop(s);
    join_within(served, Duration::from_secs(10));
}

/// A connection that never says Hello is let go after HELLO_WAIT: its
/// daemon thread ends and the peer sees the connection close. It used to
/// hold a thread and a socket for the daemon's life.
#[test]
fn a_connection_that_never_says_hello_is_let_go() {
    let core = test_core();
    let (mut s, served) = serve_one(&core);
    let t0 = Instant::now();
    assert_eq!(read_until_closed(&mut s, HELLO_WAIT * 5), Ok(0), "closed, without a frame");
    assert!(t0.elapsed() >= HELLO_WAIT / 2, "not before its wait ({:?})", t0.elapsed());
    join_within(served, Duration::from_secs(10));
    assert!(core.clients.lock().is_empty(), "never listed");
}

/// The session-end window is TOP-LEVEL (enumerable, so it receives
/// WM_QUERYENDSESSION / WM_ENDSESSION; a message-only window never does)
/// and never visible.
#[test]
fn the_shutdown_window_hears_the_session_end() {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, EnumThreadWindows, IsWindowVisible};

    unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> BOOL {
        let found = &mut *(l.0 as *mut Vec<isize>);
        found.push(h.0 as isize);
        BOOL(1)
    }
    unsafe {
        let hwnd = create_shutdown_window().expect("the window is created");
        let mut found: Vec<isize> = Vec::new();
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(collect), LPARAM(&mut found as *mut _ as isize));
        let listed = found.contains(&(hwnd.0 as isize));
        let visible = IsWindowVisible(hwnd).as_bool();
        let _ = DestroyWindow(hwnd);
        assert!(listed, "a top-level window (a message-only one hears no session end)");
        assert!(!visible, "never shown");
    }
}

/// One flush per session end, and none when the shutdown was cancelled.
#[test]
fn the_session_end_flushes_once_and_only_when_it_ends() {
    use windows::Win32::UI::WindowsAndMessaging::{WM_ENDSESSION, WM_QUERYENDSESSION};
    assert!(!flushes_at_session_end(WM_QUERYENDSESSION, 1), "the query only asks");
    assert!(!flushes_at_session_end(WM_ENDSESSION, 0), "a cancelled shutdown flushes nothing");
    assert!(flushes_at_session_end(WM_ENDSESSION, 1), "the end flushes");
}

/// A socketless controller whose replies the test reads.
fn listening_client() -> (Arc<ClientConn>, std::sync::mpsc::Receiver<Arc<[u8]>>) {
    let (tx, rx) = sync_channel(CLIENT_QUEUE_DEPTH);
    let c = Arc::new(ClientConn {
        tx,
        attached: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        scope: SCOPE_FULL,
        self_session: None,
        proto: 0,
        sock: None,
        token: None,
    });
    (c, rx)
}

fn replies(rx: &std::sync::mpsc::Receiver<Arc<[u8]>>) -> Vec<D2C> {
    rx.try_iter().map(|f| bincode::deserialize::<D2C>(&f[4..]).expect("a D2C frame")).collect()
}

/// `wait --for output P` with no `--from` is LIVE-ONLY (the protocol's
/// word): output printed before the wait never answers it. The waiter
/// started fed up to offset 0, so the post-push recheck fed it the whole
/// journal and a stale match answered at once. Output after the wait does
/// answer it; `--from 0` still scans history.
#[test]
fn a_live_only_output_wait_ignores_earlier_output() {
    use crate::protocol::{WaitCond, WaitHit};
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    let journal = super::lockorder_tests::add_journal(&core, id); // "hello\r\n"
    let (c, rx) = listening_client();
    let live = WaitCond::OutputMatch { pattern: "hello".into(), regex: false, from_off: None };
    core.handle_ctl(&c, 5, CtlRequest::Wait { id, cond: live, timeout_ms: 60_000 });
    assert!(replies(&rx).is_empty(), "the history's `hello` must not answer a live-only wait");
    // Live output does.
    let head = journal.lock().absolute_len();
    let _ = journal.lock().append(b"hello live\r\n");
    core.feed_output_waiters(id, b"hello live\r\n", head);
    match replies(&rx).as_slice() {
        [D2C::Ctl { req_id: 5, body: CtlBody::Waited { hit: WaitHit::Output { line, .. } } }] => {
            assert_eq!(line, "hello live")
        }
        other => panic!("the live line answers the wait: {other:?}"),
    }
    // Control: a history scan from 0 finds the old line at once.
    let hist = WaitCond::OutputMatch { pattern: "hello".into(), regex: false, from_off: Some(0) };
    core.handle_ctl(&c, 6, CtlRequest::Wait { id, cond: hist, timeout_ms: 60_000 });
    match replies(&rx).as_slice() {
        [D2C::Ctl { req_id: 6, body: CtlBody::Waited { hit: WaitHit::Output { line, .. } } }] => {
            assert_eq!(line, "hello")
        }
        other => panic!("--from 0 scans history: {other:?}"),
    }
}

/// Sleep acts on the spawn it chose: when the shell exits on its own during
/// the drain and a wake starts its successor under the same id, the
/// successor (the user's new session) is neither muted nor killed, and no
/// deliberate-end stamp is left for it.
#[test]
fn sleep_never_kills_the_session_woken_during_its_drain() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    super::lockorder_tests::add_session(&core, id, 7);
    let (drained, go) = testpoint::pause_for("sleep-drained", id);
    let c2 = core.clone();
    let sleeper = std::thread::spawn(move || c2.sleep_terminals(&[id]));
    drained.recv_timeout(Duration::from_secs(10)).expect("premise: the sleep drained");
    // Meanwhile: spawn 7 exits on its own (its finalizer consumes any stamp
    // and removes it), and a wake starts spawn 8.
    let _ = core.take_expected_exit(id, 7);
    drop(core.sessions.lock().remove(&id));
    super::lockorder_tests::add_session(&core, id, 8);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.asleep = false;
    }
    let kill = testpoint::arm_for("sleep-kill", id);
    go.send(()).expect("release");
    join_within(sleeper, Duration::from_secs(10));
    assert!(kill.try_recv().is_err(), "the woken spawn is not killed");
    let muted = core.sessions.lock().get(&id).map(|s| s.mute_fanout.load(Ordering::Relaxed));
    assert_eq!(muted, Some(false), "the woken spawn's output still reaches the GUI");
    assert!(!core.expected_exits.lock().contains(&id), "no deliberate-end stamp waits for the woken spawn");
}

/// Control: with no successor, sleep kills the spawn it chose.
#[test]
fn sleep_kills_the_session_it_chose() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    super::lockorder_tests::add_session(&core, id, 7);
    let kill = testpoint::arm_for("sleep-kill", id);
    core.sleep_terminals(&[id]);
    assert!(kill.try_recv().is_ok(), "the slept spawn is killed");
    assert!(core.expected_exits.lock().contains(&id), "its exit is stamped deliberate");
}

/// A deliberate kill's stamp is consumed by the exit of the spawn it
/// killed, even when that spawn exits on its own between the kill's lookup
/// and its signal: stamped after the lookup, it was left behind for the
/// NEXT spawn, whose unexpected death (an ssh link drop) then never
/// auto-reconnected.
#[test]
fn a_kill_stamp_never_outlives_the_spawn_it_was_for() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    super::lockorder_tests::add_session(&core, id, 7);
    let (cloned, go) = testpoint::pause_for("kill-cloned", id);
    let c2 = core.clone();
    let (gui, _rx) = listening_client();
    let killer = std::thread::spawn(move || c2.handle_message(&gui, C2D::KillTerminal { id }));
    cloned.recv_timeout(Duration::from_secs(10)).expect("premise: the kill holds its handle");
    // The spawn exits on its own right here; its finalizer judges the stamp.
    let stamped = core.take_expected_exit(id, 7);
    drop(core.sessions.lock().remove(&id));
    go.send(()).expect("release");
    join_within(killer, Duration::from_secs(10));
    assert!(stamped, "the exit of the spawn being killed reads as deliberate");
    assert!(!core.expected_exits.lock().contains(&id), "no stamp is left for the next spawn");
}

/// Deleting a terminal forgets its completion state, so its terminal-io
/// lane (a thread waking 4×/s) ends with it.
#[test]
fn a_deleted_terminal_leaves_no_io_lane_behind() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    core.completion.lock().insert(id, Default::default());
    core.nested_retry.lock().insert(id, 1);
    assert!(core.io_candidates().contains(&id), "premise: a hooked terminal is an io candidate");
    core.delete_terminal_inner(id);
    assert!(!core.io_candidates().contains(&id), "a deleted terminal is no io candidate");
    assert!(!core.completion.lock().contains_key(&id));
    assert!(!core.nested_retry.lock().contains_key(&id));
}

/// One error toast per 30s, the window measured from the last toast SHOWN:
/// an error recurring every few seconds no longer silences every later
/// error for ever.
#[test]
fn a_recurring_error_does_not_silence_the_next_toast() {
    let core = test_core();
    let t0 = 1_000_000u64;
    assert!(core.error_toast_due(t0), "the first error shows");
    // Every 2s for a minute: one more toast once 30s have passed.
    let shown: Vec<u64> = (1..=30).map(|i| t0 + i * 2_000).filter(|&t| core.error_toast_due(t)).collect();
    assert_eq!(shown, vec![t0 + 30_000, t0 + 60_000], "one toast per 30s from the last SHOWN one");
}

/// `read --screen` keeps a cell's zero-width extras (a combining accent, a
/// variation selector): the text is what the screen shows.
#[test]
fn read_screen_keeps_combining_marks() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    super::lockorder_tests::add_session(&core, id, 7);
    let term = core.sessions.lock().get(&id).map(|s| s.term.clone()).expect("session");
    let text = "cafe\u{301} \u{26a0}\u{fe0f} ok";
    ImmediateProcessor::new().advance(&mut *term.lock(), text.as_bytes());
    let (c, rx) = listening_client();
    core.handle_ctl(&c, 9, CtlRequest::ReadScreen { id });
    match replies(&rx).as_slice() {
        [D2C::Ctl { req_id: 9, body: CtlBody::Screen { lines, .. } }] => {
            assert_eq!(lines[0], text, "the first screen line, combining marks included")
        }
        other => panic!("a Screen reply: {other:?}"),
    }
}

/// An inner-CLI resume in a PowerShell tab is hosted by THAT tab's
/// PowerShell: a pwsh 7 tab stays pwsh 7 (it came back as Windows
/// PowerShell 5.1). Other families keep the Windows PowerShell host.
#[test]
fn a_resumed_cli_keeps_its_tabs_powershell() {
    use crate::state::ShellFamily;
    let pwsh7 = r"C:\Program Files\PowerShell\7\pwsh.exe";
    assert_eq!(resume_host_program(&ShellFamily::Pwsh, pwsh7), pwsh7);
    assert_eq!(resume_host_program(&ShellFamily::Pwsh, "pwsh"), "pwsh");
    assert_eq!(resume_host_program(&ShellFamily::Pwsh, "powershell.exe"), "powershell.exe");
    assert_eq!(resume_host_program(&ShellFamily::Other, "bash.exe"), "powershell.exe");
}

/// A controller with its own host terminal (`self_session`).
fn controller_inside(id: Uuid) -> (Arc<ClientConn>, std::sync::mpsc::Receiver<Arc<[u8]>>) {
    let (tx, rx) = sync_channel(CLIENT_QUEUE_DEPTH);
    let c = Arc::new(ClientConn {
        tx,
        attached: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        scope: SCOPE_FULL,
        self_session: Some(id),
        proto: 0,
        sock: None,
        token: None,
    });
    (c, rx)
}

/// `sleep-folder` never sleeps the folder member the calling controller
/// runs inside (it killed the caller mid-reply, the self-harm single
/// `sleep` refuses); the other members sleep.
#[test]
fn a_folder_sleep_spares_the_callers_own_terminal() {
    let core = test_core();
    let folder = Uuid::new_v4();
    core.state.lock().folders.push(crate::state::Folder {
        id: folder,
        name: "f".into(),
        collapsed: false,
        order: 0,
        color_tag: None,
    });
    let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
    for id in [me, other] {
        super::lockorder_tests::add_ssh_terminal(&core, id);
        super::lockorder_tests::add_session(&core, id, 3);
        if let Some(t) = core.state.lock().terminal_mut(id) {
            t.folder = Some(folder);
        }
    }
    let (c, rx) = controller_inside(me);
    core.handle_ctl(&c, 4, CtlRequest::SleepFolder { folder, force: true });
    assert!(matches!(replies(&rx).as_slice(), [D2C::Ctl { req_id: 4, body: CtlBody::Done }]));
    let asleep = |id: Uuid| core.state.lock().terminal(id).is_some_and(|t| t.asleep);
    assert!(!asleep(me), "the caller's own terminal is spared");
    assert!(!core.expected_exits.lock().contains(&me), "and not killed");
    assert!(asleep(other), "the other member sleeps");
    assert!(core.expected_exits.lock().contains(&other));
}

/// `retry` honors the recursion guard its `force_self` flag implies.
#[test]
fn retry_on_the_callers_own_terminal_is_refused() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    let (c, rx) = controller_inside(id);
    core.handle_ctl(&c, 2, CtlRequest::Retry { id, force_self: false });
    match replies(&rx).as_slice() {
        [D2C::Ctl { req_id: 2, body: CtlBody::Err { code, .. } }] => assert_eq!(code, "self_target"),
        other => panic!("{other:?}"),
    }
}

/// A GUI that attaches to a terminal WHILE it launches (after the launch
/// took its suspension: the GUI's boot attach racing the daemon's boot
/// restore) is served the pre-spawn world; once the spawn is published it
/// is re-synced (Reset, so it re-attaches onto the new world), like the
/// clients the suspension held. It used to get nothing: the new spawn's
/// Output on the old grid, its stream offsets short by the seam for good.
#[test]
fn a_gui_that_attaches_mid_launch_is_resynced() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = vec!["/d".into(), "/c".into(), "exit 7".into()];
        t.status = TermStatus::Dead;
        t.cwd = std::env::temp_dir();
    }
    let (tx, rx) = sync_channel(CLIENT_QUEUE_DEPTH);
    let gui = Arc::new(ClientConn {
        tx,
        attached: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        scope: SCOPE_FULL,
        self_session: None,
        proto: crate::protocol::PROTO,
        sock: None,
        token: None,
    });
    core.clients.lock().push(gui.clone());
    let (suspended, go) = testpoint::pause_for("launch-suspended", id);
    let c2 = core.clone();
    let launcher = std::thread::spawn(move || {
        let _ = c2.launch(id);
    });
    suspended.recv_timeout(Duration::from_secs(20)).expect("premise: the launch took its suspension");
    core.handle_message(&gui, C2D::Attach { id, cols: 80, rows: 24 });
    let attach: Vec<D2C> = replies(&rx);
    assert!(
        attach.iter().any(|m| matches!(m, D2C::StreamPos { id: s, .. } if *s == id)),
        "premise: the mid-launch attach was served: {attach:?}"
    );
    assert!(gui.attached.lock().contains(&id), "premise: subscribed outside the suspension");
    go.send(()).expect("release");
    join_within(launcher, Duration::from_secs(30));
    let after = replies(&rx);
    assert!(
        after.iter().any(|m| matches!(m, D2C::Reset { id: r, .. } if *r == id)),
        "the late attacher is re-synced once the spawn is published: {after:?}"
    );
}

/// The live alt-screen attach parses the journal tail between two journal
/// holds; a SPLICE in between (a held session's reattach rewrites bytes
/// before the first hold's head) must not be glued onto the pre-splice
/// reconstruction: the Replay is the reconstruction of the journal as it
/// stands at the second hold. (The delta check saw only compaction.)
#[test]
fn a_live_alt_attach_is_never_built_across_a_splice() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    let journal = super::lockorder_tests::add_journal(&core, id); // "hello\r\n"
    let _ = journal.lock().append(b"\x1b[?1049h\x1b[2J\x1b[HOLD ALT FRAME");
    super::lockorder_tests::add_session(&core, id, 3);
    let term = core.sessions.lock().get(&id).map(|s| s.term.clone()).expect("session");
    ImmediateProcessor::new().advance(&mut *term.lock(), b"\x1b[?1049h");
    let (parsed, go) = testpoint::pause_for("attach-live-alt-parsed", id);
    let (tx, rx) = sync_channel(CLIENT_QUEUE_DEPTH);
    let gui = Arc::new(ClientConn {
        tx,
        attached: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        scope: SCOPE_FULL,
        self_session: None,
        proto: crate::protocol::PROTO,
        sock: None,
        token: None,
    });
    let (c2, g2) = (core.clone(), gui.clone());
    let attach = std::thread::spawn(move || c2.handle_message(&g2, C2D::Attach { id, cols: 80, rows: 24 }));
    parsed.recv_timeout(Duration::from_secs(10)).expect("premise: hold 1 taken and parsed");
    {
        // The splice: everything after "hello\r\n" becomes a new alt frame
        // (the head moves back BEHIND the first hold's).
        let mut j = journal.lock();
        let end = j.absolute_len();
        j.splice(7, end, b"\x1b[?1049h\x1b[2J\x1b[HNEW").expect("splice");
    }
    go.send(()).expect("release");
    join_within(attach, Duration::from_secs(10));
    let replay = replies(&rx).into_iter().find_map(|m| match m {
        D2C::Replay { id: r, bytes } if r == id => Some(bytes),
        _ => None,
    });
    let want = serialize::serialize_live_alt(&journal.lock().tail(), 80, 24);
    assert_eq!(replay, Some(want), "the Replay reconstructs the journal as spliced");
}

/// A deliberate end (kill, sleep, delete) within 3s of a start is not a
/// fast exit: only a command that dies on its own counts toward the
/// "exited immediately N×" notice.
#[test]
fn a_deliberate_end_is_no_fast_exit() {
    let core = test_core();
    let id = Uuid::new_v4();
    core.mark_expected_exit(id);
    core.note_fast_exit(id, true);
    core.note_fast_exit(id, true);
    assert_eq!(core.fast_exits.lock().get(&id), None, "deliberate ends are not counted");
    let _ = core.expected_exits.lock().remove(&id);
    core.note_fast_exit(id, true);
    core.note_fast_exit(id, true);
    assert_eq!(core.fast_exits.lock().get(&id), Some(&2), "a command dying on its own is");
}

/// `run "" --wait` is refused at once (a bare Enter opens no block, so the
/// wait could only time out); `run ""` without a wait still sends it.
#[test]
fn a_blank_run_with_a_wait_is_refused() {
    use crate::protocol::RunWait;
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    super::lockorder_tests::add_session(&core, id, 3);
    let (c, rx) = listening_client();
    let wait = Some(RunWait { timeout_ms: 60_000, tail_bytes: 0 });
    core.handle_ctl(&c, 3, CtlRequest::Run { id, cmd: "   ".into(), force: true, force_self: false, wait });
    match replies(&rx).as_slice() {
        [D2C::Ctl { req_id: 3, body: CtlBody::Err { code, .. } }] => assert_eq!(code, "usage"),
        other => panic!("refused at once: {other:?}"),
    }
}
