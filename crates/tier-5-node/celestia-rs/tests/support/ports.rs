//! Loopback ports for a node process that a test starts.
//!
//! A test that starts the node binary must write the node's ports into its
//! config before the process binds them. The usual trick, bind `127.0.0.1:0`
//! and drop the listener, returns a port from the kernel's ephemeral range.
//! Until the node binds it, any concurrent test that binds `127.0.0.1:0` or
//! opens an outgoing connection can get the same port. The node then fails to
//! bind it, or the test talks to the wrong server.
//!
//! The ports here come from below the ephemeral range, which the kernel never
//! hands out by itself. Only another caller of this picker can then collide,
//! and each process starts at a random point in the range.

#![allow(
    dead_code,
    reason = "shared by several test crates through path includes, each uses only part of it"
)]

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
use std::sync::atomic::{AtomicU32, Ordering};

/// The lowest port the picker returns: above the well-known and most
/// registered service ports.
pub const LOWEST: u16 = 10_000;

/// The kernel's ephemeral port range, `[start, end]`.
///
/// Linux reports it in `/proc/sys/net/ipv4/ip_local_port_range`. macOS and
/// the BSDs use 49152..=65535 by default, and Windows too.
pub fn ephemeral_range() -> (u16, u16) {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|text| {
            let mut fields = text.split_whitespace().map(str::parse::<u16>);
            Some((fields.next()?.ok()?, fields.next()?.ok()?))
        })
        .unwrap_or((49_152, 65_535))
}

/// Returns `count` distinct free `127.0.0.1` ports below the ephemeral range.
///
/// Each port was free when it was checked. Nothing holds it afterwards, so
/// write the ports into the node's config and start the node soon after.
pub fn node_ports(count: usize) -> Vec<SocketAddr> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let (ephemeral_start, _) = ephemeral_range();
    assert!(
        ephemeral_start > LOWEST + 1_000,
        "the ephemeral range starts at {ephemeral_start}, which leaves no room for node ports"
    );
    let span = u32::from(ephemeral_start - LOWEST);
    // A random start per process keeps concurrent test processes apart.
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    let start = u32::try_from(hasher.finish() % u64::from(span)).unwrap();

    let mut picked = Vec::with_capacity(count);
    for _ in 0..span {
        if picked.len() == count {
            break;
        }
        let offset = (start + NEXT.fetch_add(1, Ordering::Relaxed)) % span;
        let port = LOWEST + u16::try_from(offset).unwrap();
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        if TcpListener::bind(addr).is_ok() {
            picked.push(addr);
        }
    }
    assert_eq!(
        picked.len(),
        count,
        "found only {} free ports in {LOWEST}..{ephemeral_start}",
        picked.len()
    );
    picked
}
