//! R10-E: which process LISTENS on a loopback TCP port (GetExtendedTcpTable).
//!
//! An image named `pulse.exe` at a record's pid does not show that the pid
//! serves the record's port: another Pulse process (a GUI, a sandboxed
//! daemon) can hold the pid while something else listens on the port. The
//! older-service notice tells the user to END a process, so the record's
//! pid must be shown to own the listening socket first.

use windows::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER};

/// Who listens on a port that `127.0.0.1` connects to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortOwner {
    /// This process owns the listening socket.
    Pid(u32),
    /// Nothing listens there.
    Nobody,
    /// The table could not be read: ownership is not known.
    Unknown,
}

const AF_INET: u32 = 2;
const AF_INET6: u32 = 23;
const LISTEN: u32 = 2; // MIB_TCP_STATE_LISTEN
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// One listening row: local address (v4 as 4 bytes, v6 as 16), port, pid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub addr: Vec<u8>,
    pub port: u16,
    pub pid: u32,
}

/// The production lookup: the owner of the listener `127.0.0.1:port`
/// reaches (IPv4 rows, then a dual-stack IPv6 wildcard).
pub fn listener_of(port: u16) -> PortOwner {
    let (Some(v4), v6) = (rows(AF_INET), rows(AF_INET6)) else {
        return PortOwner::Unknown;
    };
    owner_in(&v4, v6.as_deref(), port)
}

/// (pure) Which row a connect to `127.0.0.1:port` reaches: an exact
/// `127.0.0.1` listener first (Windows prefers the more specific bind),
/// then `0.0.0.0`, then a dual-stack `::`. A v6 table that could not be read
/// makes "nobody" unprovable, so it is Unknown.
pub(crate) fn owner_in(v4: &[Row], v6: Option<&[Row]>, port: u16) -> PortOwner {
    let find = |rows: &[Row], addr: &[u8]| rows.iter().find(|r| r.port == port && r.addr == addr).map(|r| r.pid);
    if let Some(pid) = find(v4, &[127, 0, 0, 1]).or_else(|| find(v4, &[0, 0, 0, 0])) {
        return PortOwner::Pid(pid);
    }
    match v6 {
        Some(v6) => find(v6, &[0; 16]).map_or(PortOwner::Nobody, PortOwner::Pid),
        None => PortOwner::Unknown,
    }
}

/// The listening rows of one address family, or None when the table
/// cannot be read.
fn rows(family: u32) -> Option<Vec<Row>> {
    // Row sizes in u32 words: MIB_TCPROW_OWNER_PID is 6, MIB_TCP6ROW_OWNER_PID 14.
    let words = if family == AF_INET { 6 } else { 14 };
    let mut size: u32 = 0;
    // u32 storage: the table is a sequence of u32 fields (4-byte aligned).
    let mut buf: Vec<u32> = Vec::new();
    for _ in 0..4 {
        let ptr = (!buf.is_empty()).then(|| buf.as_mut_ptr().cast::<core::ffi::c_void>());
        // SAFETY: `ptr` is None or points at `size` writable bytes (`buf`
        // has `size / 4` rounded-up u32s); `size` is in/out per the API.
        let rc = unsafe { GetExtendedTcpTable(ptr, &mut size, false, family, TCP_TABLE_OWNER_PID_LISTENER, 0) };
        match rc {
            0 if !buf.is_empty() => return Some(parse(&buf, (size as usize) / 4, words, family)),
            0 | ERROR_INSUFFICIENT_BUFFER => buf = vec![0u32; (size as usize).div_ceil(4) + 64],
            _ => return None,
        }
        size = u32::try_from(buf.len() * 4).ok()?;
    }
    None
}

/// Rows out of a raw table: `dwNumEntries`, then the rows, all bounded by
/// the `used` words the API reported.
fn parse(buf: &[u32], used: usize, words: usize, family: u32) -> Vec<Row> {
    let used = used.min(buf.len());
    let Some(&n) = buf.first() else { return Vec::new() };
    let body = &buf[1..used.max(1)];
    body.chunks_exact(words)
        .take(n as usize)
        .filter_map(|w| {
            let (addr, port, state, pid) = if family == AF_INET {
                (w[1].to_ne_bytes().to_vec(), w[2], w[0], w[5])
            } else {
                let addr: Vec<u8> = w[0..4].iter().flat_map(|x| x.to_ne_bytes()).collect();
                (addr, w[5], w[12], w[13])
            };
            // dwLocalPort: the port in network byte order, in the low 16 bits.
            let port = u16::from_be_bytes([(port & 0xff) as u8, ((port >> 8) & 0xff) as u8]);
            (state == LISTEN).then_some(Row { addr, port, pid })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(addr: &[u8], port: u16, pid: u32) -> Row {
        Row { addr: addr.to_vec(), port, pid }
    }

    #[test]
    fn the_listener_a_loopback_connect_reaches_is_chosen() {
        let v4 = vec![row(&[0, 0, 0, 0], 80, 1), row(&[127, 0, 0, 1], 80, 2), row(&[127, 0, 0, 1], 81, 3)];
        assert_eq!(owner_in(&v4, Some(&[]), 80), PortOwner::Pid(2), "the exact loopback bind first");
        assert_eq!(owner_in(&v4[..1], Some(&[]), 80), PortOwner::Pid(1), "then the wildcard");
        assert_eq!(owner_in(&v4, Some(&[row(&[0; 16], 82, 9)]), 82), PortOwner::Pid(9), "then dual-stack ::");
        assert_eq!(owner_in(&v4, Some(&[]), 83), PortOwner::Nobody);
        assert_eq!(owner_in(&v4, None, 83), PortOwner::Unknown, "an unread v6 table proves nothing");
        assert_eq!(owner_in(&[row(&[10, 0, 0, 5], 84, 4)], Some(&[]), 84), PortOwner::Nobody, "another interface");
    }

    /// The real table: a listener this test binds is owned by this process;
    /// the port after it is closed has no owner.
    #[test]
    fn the_real_table_names_this_process_as_the_owner() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert_eq!(listener_of(port), PortOwner::Pid(std::process::id()));
        drop(l);
        assert_eq!(listener_of(port), PortOwner::Nobody);
    }
}
