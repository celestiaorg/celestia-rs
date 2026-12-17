//! Checks `support::ports`, the port picker for tests that start a node process.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code: a failed unwrap or panic is a test failure"
)]

#[path = "support/ports.rs"]
mod ports;

use std::collections::HashSet;
use std::net::TcpListener;

#[test]
fn node_ports_are_distinct_free_and_below_the_ephemeral_range() {
    let (ephemeral_start, _) = ports::ephemeral_range();
    let picked = ports::node_ports(64);
    assert_eq!(picked.len(), 64);
    assert_eq!(picked.iter().collect::<HashSet<_>>().len(), 64);
    for addr in &picked {
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
        assert!(
            addr.port() >= ports::LOWEST,
            "{addr} is a privileged or well-known port"
        );
        assert!(
            addr.port() < ephemeral_start,
            "{addr} is in the ephemeral range"
        );
        // Nothing holds the port after the picker returns.
        TcpListener::bind(addr).unwrap();
    }
}

#[test]
fn a_bound_ephemeral_listener_never_receives_a_node_port() {
    // Listeners other tests open with `bind(":0")` come from the ephemeral
    // range, so no picked port can belong to one of them.
    let listeners: Vec<_> = (0..64)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let taken: HashSet<_> = listeners
        .iter()
        .map(|listener| listener.local_addr().unwrap().port())
        .collect();
    for addr in ports::node_ports(64) {
        assert!(
            !taken.contains(&addr.port()),
            "{addr} is held by a listener"
        );
    }
}
