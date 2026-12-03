//! Round 14, integration: what the merge of the five sections had to decide
//! itself. A child of `lockorder_tests`, whose fixtures it shares.

use super::*;

/// R14 (integration): the test suite never reaches a network. A watched
/// full test run (every ssh/sftp/scp process recorded with its parent) saw
/// `sftp … -- h sftp` spawned against the fixtures' placeholder host `u@h`
/// (a bare `claude` exec in an ssh-terminal fixture started the M0 listing
/// leg). Both side-lane spawn points refuse an ssh, sftp or scp program in a
/// test build — an error, nothing spawned, the attempt counted — and the
/// fixture that reached it primes its listing. Pinned here at the spawn
/// points themselves, with a host that would not resolve anyway.
#[test]
fn the_test_suite_never_spawns_ssh_or_sftp() {
    use crate::ssh_transport::{run_hidden, run_sftp, TEST_NETWORK_REFUSED};
    let before = TEST_NETWORK_REFUSED.load(Ordering::SeqCst);
    let args = vec!["-o".to_string(), "BatchMode=yes".to_string(), "u@h.invalid".to_string(), "true".to_string()];
    for program in ["ssh", "C:\\WINDOWS\\System32\\OpenSSH\\ssh.exe", "scp.exe"] {
        let e = run_hidden(program, &args, None, Duration::from_secs(2)).expect_err("never spawned");
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{program}: refused as an unreachable host would be: {e}");
    }
    let e = run_sftp(std::path::Path::new("C:\\WINDOWS\\System32\\OpenSSH\\sftp.exe"), &args, Some(Duration::from_secs(2)), None).expect_err("never spawned");
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(TEST_NETWORK_REFUSED.load(Ordering::SeqCst) >= before + 4, "every attempt is counted");
    // Control: a program that is no network client still runs.
    let out = run_hidden("cmd.exe", &["/d".into(), "/c".into(), "echo LOCAL".into()], None, Duration::from_secs(10)).expect("a local program runs");
    assert!(String::from_utf8_lossy(&out.stdout).contains("LOCAL"));
}
