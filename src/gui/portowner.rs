//! R10-E / R11-E: which process serves a loopback TCP port
//! (GetExtendedTcpTable).
//!
//! An image named `pulse.exe` at a record's pid does not show that the pid
//! serves the record's port: another Pulse process (a GUI, a sandboxed
//! daemon) can hold the pid while something else listens on the port. The
//! older-service notice tells the user to END a process, so the record's
//! pid must be shown to serve the port first.
//!
//! Two kinds of evidence (R11-E, Astra 13):
//! - `listener_of`: the LISTENING rows on the port. Only an unambiguous
//!   answer is a pid: every row that a connect to `127.0.0.1` could reach
//!   belongs to ONE process, and an IPv4 row is among them (Windows lists a
//!   dual-stack `::` socket in the IPv4 table too, as `0.0.0.0`). IPv6-only
//!   evidence (a `::` or v4-mapped row with no IPv4 row), or rows of several
//!   processes (shared bindings), are `Unknown`. This is a fast path to
//!   "stale" only.
//! - `server_of`: the server side of an ESTABLISHED connection's own tuple
//!   (local = the port, remote = our client's ephemeral port). The process
//!   owning that row accepted (or holds in its backlog) exactly this
//!   connection, whatever the listener table said a moment earlier. Only this
//!   names a pid to the user.

use std::net::{IpAddr, SocketAddr, TcpStream};

use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, TCP_TABLE_CLASS, TCP_TABLE_OWNER_PID_CONNECTIONS, TCP_TABLE_OWNER_PID_LISTENER,
};

/// Who serves a port that `127.0.0.1` connects to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortOwner {
    /// This process owns the socket.
    Pid(u32),
    /// Nothing listens there.
    Nobody,
    /// Not provable: the table could not be read, the rows are ambiguous,
    /// or the only evidence is IPv6.
    Unknown,
}

const AF_INET: u32 = 2;
const AF_INET6: u32 = 23;
const CLOSED: u32 = 1; // MIB_TCP_STATE_CLOSED
const LISTEN: u32 = 2; // MIB_TCP_STATE_LISTEN
const TIME_WAIT: u32 = 11; // MIB_TCP_STATE_TIME_WAIT
const DELETE_TCB: u32 = 12; // MIB_TCP_STATE_DELETE_TCB
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// One table row: local and remote address (v4 as 4 bytes, v6 as 16),
/// ports, state, owning pid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub addr: Vec<u8>,
    pub port: u16,
    pub raddr: Vec<u8>,
    pub rport: u16,
    pub state: u32,
    pub pid: u32,
}

/// The production listener lookup for `127.0.0.1:port`.
pub fn listener_of(port: u16) -> PortOwner {
    let (Some(v4), v6) = (rows(AF_INET, TCP_TABLE_OWNER_PID_LISTENER), rows(AF_INET6, TCP_TABLE_OWNER_PID_LISTENER)) else {
        return PortOwner::Unknown;
    };
    owner_in(&v4, v6.as_deref(), port)
}

fn v4_mapped(a: [u8; 4]) -> Vec<u8> {
    let mut v = vec![0u8; 10];
    v.extend_from_slice(&[0xff, 0xff]);
    v.extend_from_slice(&a);
    v
}

/// (pure) The owner of the listeners a connect to `127.0.0.1:port` could
/// reach: IPv4 rows at `127.0.0.1` or `0.0.0.0`, IPv6 rows at `::` or at a
/// v4-mapped loopback/any address. A pid only when every such row is one
/// process's AND an IPv4 row is among them; no such row (with both tables
/// read) is Nobody; anything else is Unknown.
pub(crate) fn owner_in(v4: &[Row], v6: Option<&[Row]>, port: u16) -> PortOwner {
    let listening = |r: &&Row| r.port == port && r.state == LISTEN;
    let v4_rows: Vec<&Row> =
        v4.iter().filter(listening).filter(|r| r.addr == [127, 0, 0, 1] || r.addr == [0, 0, 0, 0]).collect();
    let Some(v6) = v6 else {
        // An unread v6 table makes neither "nobody" nor "only this pid"
        // provable.
        return PortOwner::Unknown;
    };
    let v6_reach = [vec![0u8; 16], v4_mapped([127, 0, 0, 1]), v4_mapped([0, 0, 0, 0])];
    let v6_rows: Vec<&Row> = v6.iter().filter(listening).filter(|r| v6_reach.contains(&r.addr)).collect();
    let Some(first) = v4_rows.first().or(v6_rows.first()) else {
        return PortOwner::Nobody;
    };
    if v4_rows.is_empty() {
        // IPv6-only evidence: a `::` socket accepts IPv4 only if dual-stack,
        // which the table does not say.
        return PortOwner::Unknown;
    }
    if v4_rows.iter().chain(&v6_rows).any(|r| r.pid != first.pid || r.pid == 0) {
        // Several processes could take the connection (or a row only the
        // kernel holds names nobody: R12-E).
        return PortOwner::Unknown;
    }
    PortOwner::Pid(first.pid)
}

/// The production check of a connected loopback stream: the process owning
/// the SERVER side of this very connection.
pub fn server_of(stream: &TcpStream) -> PortOwner {
    let (Ok(client), Ok(server)) = (stream.local_addr(), stream.peer_addr()) else {
        return PortOwner::Unknown;
    };
    server_for(client, server)
}

/// `server_of` by the connection's two ends (the real tables).
pub(crate) fn server_for(client: SocketAddr, server: SocketAddr) -> PortOwner {
    let (Some(v4), Some(v6)) = (rows(AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS), rows(AF_INET6, TCP_TABLE_OWNER_PID_CONNECTIONS)) else {
        return PortOwner::Unknown;
    };
    server_in(&v4, &v6, client, server)
}

/// R12-E (Neon 1 F5): a connection row that can name the process holding
/// it: not a listener, not a closed tuple the KERNEL keeps (`TIME_WAIT`,
/// `DELETE_TCB`, `CLOSED`: once the server closed its accepted socket, the
/// row stays with `dwOwningPid` 0), and never pid 0 at all. R11 took such a
/// row for "pid 0 accepted the connection: a stale record" and started a
/// second service over a live one.
fn accepting(r: &Row) -> bool {
    r.state != LISTEN && !matches!(r.state, CLOSED | TIME_WAIT | DELETE_TCB) && r.pid != 0
}

/// (pure) The row whose LOCAL end is `server` and REMOTE end is `client`:
/// in the v4 table, or (a dual-stack listener accepted it) in the v6 table
/// as v4-mapped addresses. Exactly one such row names its pid; none, or
/// several, is Unknown.
pub(crate) fn server_in(v4: &[Row], v6: &[Row], client: SocketAddr, server: SocketAddr) -> PortOwner {
    let (IpAddr::V4(c), IpAddr::V4(s)) = (client.ip(), server.ip()) else {
        return PortOwner::Unknown;
    };
    let hits: Vec<u32> = v4
        .iter()
        .filter(|r| accepting(r) && r.addr == s.octets() && r.port == server.port() && r.raddr == c.octets() && r.rport == client.port())
        .chain(v6.iter().filter(|r| {
            accepting(r)
                && r.addr == v4_mapped(s.octets())
                && r.port == server.port()
                && r.raddr == v4_mapped(c.octets())
                && r.rport == client.port()
        }))
        .map(|r| r.pid)
        .collect();
    match hits.as_slice() {
        [pid] => PortOwner::Pid(*pid),
        _ => PortOwner::Unknown,
    }
}

/// The rows of one address family and table class, or None when the table
/// cannot be read.
fn rows(family: u32, class: TCP_TABLE_CLASS) -> Option<Vec<Row>> {
    // Row sizes in u32 words: MIB_TCPROW_OWNER_PID is 6, MIB_TCP6ROW_OWNER_PID 14.
    let words = if family == AF_INET { 6 } else { 14 };
    let mut size: u32 = 0;
    // u32 storage: the table is a sequence of u32 fields (4-byte aligned).
    let mut buf: Vec<u32> = Vec::new();
    for _ in 0..4 {
        let ptr = (!buf.is_empty()).then(|| buf.as_mut_ptr().cast::<core::ffi::c_void>());
        // SAFETY: `ptr` is None or points at `size` writable bytes (`buf`
        // has `size / 4` rounded-up u32s); `size` is in/out per the API.
        let rc = unsafe { GetExtendedTcpTable(ptr, &mut size, false, family, class, 0) };
        match rc {
            0 if !buf.is_empty() => return Some(parse(&buf, (size as usize) / 4, words, family)),
            0 | ERROR_INSUFFICIENT_BUFFER => buf = vec![0u32; (size as usize).div_ceil(4) + 64],
            _ => return None,
        }
        size = u32::try_from(buf.len() * 4).ok()?;
    }
    None
}

/// dwLocalPort/dwRemotePort: the port in network byte order, in the low 16 bits.
fn port_of(w: u32) -> u16 {
    u16::from_be_bytes([(w & 0xff) as u8, ((w >> 8) & 0xff) as u8])
}

/// Rows out of a raw table: `dwNumEntries`, then the rows, all bounded by
/// the `used` words the API reported.
fn parse(buf: &[u32], used: usize, words: usize, family: u32) -> Vec<Row> {
    let used = used.min(buf.len());
    let Some(&n) = buf.first() else { return Vec::new() };
    let body = &buf[1..used.max(1)];
    let bytes = |ws: &[u32]| -> Vec<u8> { ws.iter().flat_map(|x| x.to_ne_bytes()).collect() };
    body.chunks_exact(words)
        .take(n as usize)
        .map(|w| {
            if family == AF_INET {
                // dwState, dwLocalAddr, dwLocalPort, dwRemoteAddr, dwRemotePort, dwOwningPid
                Row { addr: bytes(&w[1..2]), port: port_of(w[2]), raddr: bytes(&w[3..4]), rport: port_of(w[4]), state: w[0], pid: w[5] }
            } else {
                // ucLocalAddr[16], dwLocalScopeId, dwLocalPort, ucRemoteAddr[16],
                // dwRemoteScopeId, dwRemotePort, dwState, dwOwningPid
                Row { addr: bytes(&w[0..4]), port: port_of(w[5]), raddr: bytes(&w[6..10]), rport: port_of(w[11]), state: w[12], pid: w[13] }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(addr: &[u8], port: u16, pid: u32) -> Row {
        Row { addr: addr.to_vec(), port, raddr: vec![0; addr.len()], rport: 0, state: LISTEN, pid }
    }

    #[test]
    fn only_an_unambiguous_ipv4_listener_is_an_owner() {
        let v4 = vec![row(&[0, 0, 0, 0], 80, 1), row(&[127, 0, 0, 1], 80, 2), row(&[127, 0, 0, 1], 81, 3)];
        assert_eq!(owner_in(&v4, Some(&[]), 80), PortOwner::Unknown, "two processes could take it (shared bindings)");
        assert_eq!(owner_in(&v4[1..], Some(&[]), 80), PortOwner::Pid(2), "the one loopback listener");
        assert_eq!(owner_in(&v4[..1], Some(&[]), 80), PortOwner::Pid(1), "the one wildcard listener");
        assert_eq!(
            owner_in(&[row(&[127, 0, 0, 1], 80, 2), row(&[0, 0, 0, 0], 80, 2)], Some(&[row(&[0; 16], 80, 2)]), 80),
            PortOwner::Pid(2),
            "every reachable row is one process's"
        );
        // R11-E (Astra 13): IPv6 evidence.
        assert_eq!(owner_in(&v4, Some(&[row(&[0; 16], 82, 9)]), 82), PortOwner::Unknown, "IPv6-only `::`: dual-stack or not is unknown");
        assert_eq!(owner_in(&v4, Some(&[row(&v4_mapped([127, 0, 0, 1]), 82, 9)]), 82), PortOwner::Unknown, "v4-mapped only");
        assert_eq!(
            owner_in(&[row(&[127, 0, 0, 1], 83, 2)], Some(&[row(&[0; 16], 83, 9)]), 83),
            PortOwner::Unknown,
            "an IPv4 listener and another process's `::`"
        );
        let mut v6_loopback = vec![0u8; 16];
        v6_loopback[15] = 1;
        assert_eq!(owner_in(&[], Some(&[row(&v6_loopback, 84, 9)]), 84), PortOwner::Nobody, "`::1` never takes 127.0.0.1");
        assert_eq!(owner_in(&v4, Some(&[]), 85), PortOwner::Nobody);
        assert_eq!(owner_in(&v4, None, 85), PortOwner::Unknown, "an unread v6 table proves nothing");
        assert_eq!(owner_in(&[row(&[10, 0, 0, 5], 86, 4)], Some(&[]), 86), PortOwner::Nobody, "another interface");
        let mut established = row(&[127, 0, 0, 1], 87, 5);
        established.state = 5;
        assert_eq!(owner_in(&[established], Some(&[]), 87), PortOwner::Nobody, "a connection is not a listener");
    }

    #[test]
    fn the_server_side_of_the_tuple_names_who_accepted() {
        let client: SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let server: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let conn = |addr: Vec<u8>, port, raddr: Vec<u8>, rport, pid| Row { addr, port, raddr, rport, state: 5, pid };
        let ours = conn(vec![127, 0, 0, 1], 50000, vec![127, 0, 0, 1], 4000, 1); // the client side
        let theirs = conn(vec![127, 0, 0, 1], 4000, vec![127, 0, 0, 1], 50000, 7);
        assert_eq!(server_in(&[ours.clone(), theirs.clone()], &[], client, server), PortOwner::Pid(7));
        let mapped = conn(v4_mapped([127, 0, 0, 1]), 4000, v4_mapped([127, 0, 0, 1]), 50000, 8);
        assert_eq!(server_in(std::slice::from_ref(&ours), &[mapped], client, server), PortOwner::Pid(8), "a dual-stack listener's accepted row");
        assert_eq!(server_in(std::slice::from_ref(&ours), &[], client, server), PortOwner::Unknown, "no server row");
        let other = conn(vec![127, 0, 0, 1], 4000, vec![127, 0, 0, 1], 50001, 9);
        assert_eq!(server_in(&[ours, other], &[], client, server), PortOwner::Unknown, "another client's connection");
    }

    /// R12-E (Neon 1 F5): a closed tuple the kernel keeps (`TIME_WAIT`,
    /// `DELETE_TCB`, `CLOSED`) or any pid-0 row never names who accepted:
    /// Unknown, never `Pid(0)` ("pid 0 accepted it: a stale record").
    #[test]
    fn a_closed_or_kernel_owned_row_names_nobody() {
        let client: SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let server: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let conn = |state, pid| Row { addr: vec![127, 0, 0, 1], port: 4000, raddr: vec![127, 0, 0, 1], rport: 50000, state, pid };
        for state in [TIME_WAIT, DELETE_TCB, CLOSED] {
            assert_eq!(server_in(&[conn(state, 0)], &[], client, server), PortOwner::Unknown, "state {state}, pid 0");
            assert_eq!(server_in(&[conn(state, 7)], &[], client, server), PortOwner::Unknown, "state {state}: closed");
        }
        assert_eq!(server_in(&[conn(5, 0)], &[], client, server), PortOwner::Unknown, "an established row of pid 0");
        assert_eq!(server_in(&[conn(TIME_WAIT, 0), conn(5, 7)], &[], client, server), PortOwner::Pid(7), "the live row still names its pid");
        assert_eq!(server_in(&[conn(8 /* CLOSE_WAIT */, 7)], &[], client, server), PortOwner::Pid(7), "a half-closed live socket is still its process's");
        assert_eq!(owner_in(&[row(&[127, 0, 0, 1], 88, 0)], Some(&[]), 88), PortOwner::Unknown, "a pid-0 listener row");
    }

    /// The real tables: the server side of a connection whose server closed
    /// first sits in TIME_WAIT owned by pid 0 once both ends are closed, and
    /// is never named (R11 named "pid 0").
    #[test]
    fn a_real_time_wait_tuple_is_not_an_owner() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        let (client, server) = (c.local_addr().unwrap(), c.peer_addr().unwrap());
        // The server closes first (it enters TIME_WAIT), then the client.
        drop(s);
        let mut buf = [0u8; 1];
        use std::io::Read as _;
        assert_eq!((&c).read(&mut buf).unwrap(), 0, "the server's close reached the client");
        drop(c);
        drop(l);
        let v4 = rows(AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS).unwrap();
        let row = v4
            .iter()
            .find(|r| r.addr == [127, 0, 0, 1] && r.port == server.port() && r.rport == client.port())
            .expect("premise: the server side's tuple is still in the table");
        assert_eq!((row.state, row.pid), (TIME_WAIT, 0), "premise: a kernel-held TIME_WAIT row");
        assert_eq!(server_for(client, server), PortOwner::Unknown);
    }

    /// The real tables: a listener this test binds on 127.0.0.1 is owned by
    /// this process; the port after it is closed has no owner; and the
    /// accepted side of a real connection is this process.
    #[test]
    fn the_real_table_names_this_process_as_the_owner() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert_eq!(listener_of(port), PortOwner::Pid(std::process::id()));
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        assert_eq!(server_of(&s), PortOwner::Pid(std::process::id()), "the accepted side, by its tuple");
        drop(s);
        drop(l);
        assert_eq!(listener_of(port), PortOwner::Nobody);
    }

    /// R11-E (Astra 13), the real IPv6 cases: an IPv6-only `[::]` listener
    /// is NOT an owner of the IPv4 port (R10 named its pid; 127.0.0.1 is
    /// refused there); a DUAL-STACK `[::]` listener, which Windows also
    /// lists in the IPv4 table, is, and the connection it accepts (a
    /// v4-mapped row of the IPv6 connection table) names it by its tuple.
    #[test]
    fn an_ipv6_listener_is_named_only_by_the_connection_it_accepts() {
        use socket2::{Domain, Socket, Type};
        // IPv6-only.
        let s = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
        s.set_only_v6(true).unwrap();
        s.bind(&"[::]:0".parse::<SocketAddr>().unwrap().into()).unwrap();
        s.listen(8).unwrap();
        let port = s.local_addr().unwrap().as_socket().unwrap().port();
        assert_eq!(listener_of(port), PortOwner::Unknown, "IPv6-only evidence");
        drop(s);
        // Dual-stack.
        let s = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
        s.set_only_v6(false).unwrap();
        s.bind(&"[::]:0".parse::<SocketAddr>().unwrap().into()).unwrap();
        s.listen(8).unwrap();
        let port = s.local_addr().unwrap().as_socket().unwrap().port();
        // Windows lists a dual-stack socket in the IPv4 table as well (a
        // `0.0.0.0` row of the same pid): real IPv4 evidence.
        assert_eq!(listener_of(port), PortOwner::Pid(std::process::id()), "listed as an IPv4 listener too");
        let c = TcpStream::connect(("127.0.0.1", port)).expect("a dual-stack listener takes IPv4");
        assert_eq!(server_of(&c), PortOwner::Pid(std::process::id()), "named by the connection it accepted");
        drop(c);
        drop(s);
    }
}
