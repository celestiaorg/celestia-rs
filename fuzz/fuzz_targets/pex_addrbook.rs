//! The peer address book and the addresses peers send (`PexAddrs`). A
//! peer can send any addresses; the book decides what the node dials.
//!
//! Input: `[flags, operations...]`, `[op, a, b, c]` each (see [`run`]):
//! addresses from a source (routable, private, loopback, link-local,
//! unspecified, documentation and IPv6 ranges; our own address; private
//! peer IDs), a `PexAddrs` message from the input bytes, marks (good,
//! attempt, bad with a ban), removals, selections, block ranges, and a
//! save to a file with a load into a new book.
//!
//! Checked beyond "does not panic":
//! - an address is added or refused for the reason Go gives, in Go's
//!   order: invalid, banned, private peer, private source, our own
//!   address, not routable (strict mode);
//! - the book never holds an invalid address, our own address, a private
//!   peer, a banned peer or (strict mode) an address that is not
//!   routable;
//! - the size is the number of known addresses; a new address is in one
//!   to four new buckets, an old one in one old bucket;
//! - an address marked bad is gone and banned; a removed address is gone;
//!   an address marked good is old;
//! - selections hold only known addresses, each one time, and at most
//!   250 for the biased selection; a capped `PexAddrs` message fits the
//!   channel's message size;
//! - a saved book loads into a new book with the same addresses.
#![no_main]

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use celestia_core_proto::tendermint::p2p as pb;
use libfuzzer_sys::fuzz_target;
use p2p::pex::addrbook::{AddrBook, AddrBookError, MAX_GET_SELECTION};
use p2p::pex::reactor::{MAX_MSG_SIZE, cap_addresses};
use p2p::{NetAddress, NodeId};
use prost::Message as _;

const OPS_MAX: usize = 96;

fn id(x: u8) -> NodeId {
    NodeId([x % 48; 20])
}

fn ip(kind: u8, c: u8) -> IpAddr {
    match kind % 16 {
        // Routable, in several /16 groups.
        k @ 0..=5 => IpAddr::V4(Ipv4Addr::new(8 + k * 17, c, c >> 4, 1)),
        6 => IpAddr::V4(Ipv4Addr::new(10, c, 0, 1)),
        7 => IpAddr::V4(Ipv4Addr::new(192, 168, c, 1)),
        8 => IpAddr::V4(Ipv4Addr::new(127, 0, 0, c)),
        9 => IpAddr::V4(Ipv4Addr::new(169, 254, c, 1)),
        10 => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        11 => IpAddr::V4(Ipv4Addr::BROADCAST),
        12 => IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, u16::from(c))),
        13 => IpAddr::V6(Ipv6Addr::new(0x2a00, 0x1450, u16::from(c), 0, 0, 0, 0, 1)),
        14 => IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, u16::from(c))),
        _ => IpAddr::V6(Ipv4Addr::new(8, 8, c, 1).to_ipv6_mapped()),
    }
}

fn address(a: u8, b: u8, c: u8) -> NetAddress {
    let mut address = NetAddress::with_id(id(a), ip(b, c), 26_000 + u16::from(c >> 5));
    if a == 255 {
        address.id = None;
    }
    address
}

struct Rules {
    strict: bool,
    ours: NetAddress,
    private: [NodeId; 2],
}

/// Why Go refuses the address, if it does.
fn refusal(book: &AddrBook, rules: &Rules, addr: &NetAddress, src: &NetAddress) -> Option<u8> {
    let Some(id) = addr.id else { return Some(0) };
    if addr.valid().is_err() {
        Some(0)
    } else if book.is_banned(addr) {
        Some(1)
    } else if rules.private.contains(&id) {
        Some(2)
    } else if src.id.is_some_and(|s| rules.private.contains(&s)) {
        Some(3)
    } else if addr.to_string() == rules.ours.to_string() {
        Some(4)
    } else if rules.strict && !addr.routable() {
        Some(5)
    } else {
        None
    }
}

fn reason(error: &AddrBookError) -> u8 {
    match error {
        AddrBookError::Invalid(_) => 0,
        AddrBookError::Banned(_) => 1,
        AddrBookError::Private(_) => 2,
        AddrBookError::PrivateSrc(_) => 3,
        AddrBookError::SelfAddr(_) => 4,
        AddrBookError::NonRoutable(_) => 5,
        AddrBookError::Internal(_) => 6,
    }
}

fn add(book: &AddrBook, rules: &Rules, addr: &NetAddress, src: &NetAddress) {
    let expected = refusal(book, rules, addr, src);
    let known = book.has_address(addr);
    match book.add_address(addr, src) {
        Ok(()) => {
            assert_eq!(expected, None, "added {addr}, which Go refuses");
            assert!(
                known || book.has_address(addr),
                "{addr} was added and is not known"
            );
        }
        Err(e) => assert_eq!(Some(reason(&e)), expected, "{addr}: {e}"),
    }
}

fn check(book: &AddrBook, rules: &Rules) {
    let known = book.known_addresses();
    assert_eq!(book.size(), known.len(), "the size is wrong");
    assert_eq!(book.is_empty(), known.is_empty());
    for ka in &known {
        let addr = &ka.addr;
        assert!(addr.valid().is_ok(), "the book holds the invalid {addr}");
        assert!(!book.is_banned(addr), "the book holds the banned {addr}");
        assert!(!book.our_address(addr), "the book holds our address");
        let id = addr.id.expect("a valid address has an ID");
        assert!(
            !rules.private.contains(&id),
            "the book holds a private peer"
        );
        assert!(!rules.strict || addr.routable(), "the book holds {addr}");
        assert!(book.has_address(addr));
        assert_eq!(book.is_good(addr), ka.is_old());
        if ka.is_old() {
            assert_eq!(ka.buckets.len(), 1, "an old address in {:?}", ka.buckets);
        } else {
            assert!(ka.is_new());
            assert!((1..=4).contains(&ka.buckets.len()), "{:?}", ka.buckets);
        }
    }
}

fn check_selection(book: &AddrBook, selection: &[NetAddress]) {
    let mut seen = BTreeSet::new();
    for addr in selection {
        assert!(book.has_address(addr), "selected the unknown {addr}");
        assert!(seen.insert(addr.to_string()), "selected {addr} two times");
    }
}

fn run(data: &[u8]) {
    static RUN: AtomicUsize = AtomicUsize::new(0);
    let Some((&flags, script)) = data.split_first() else {
        return;
    };
    let path = std::env::temp_dir().join(format!(
        "fuzz-addrbook-{}-{}.json",
        std::process::id(),
        RUN.fetch_add(1, Ordering::Relaxed) % 4
    ));
    let rules = Rules {
        strict: flags & 1 == 1,
        ours: address(40, 0, 7),
        private: [id(41), id(42)],
    };
    let book = AddrBook::new(Some(path.clone()), rules.strict);
    book.add_our_address(&rules.ours);
    book.add_private_ids(&rules.private);
    // The peer whose `PexAddrs` messages the node reads.
    let peer = address(43, 1, 9);

    for op in script.chunks_exact(4).take(OPS_MAX) {
        let [kind, a, b, c] = [op[0], op[1], op[2], op[3]];
        let addr = address(a, b, c);
        match kind % 11 {
            0 | 1 => add(&book, &rules, &addr, &address(c, kind >> 4, a)),
            // A peer's `PexAddrs`, as the reactor takes it.
            2 => {
                let start = usize::from(a) % data.len();
                let end = (start + usize::from(b) * 2).min(data.len());
                if let Ok(message) =
                    celestia_core_proto::gogo_decode::<pb::Message>(&data[start..end])
                    && let Some(pb::message::Sum::PexAddrs(list)) = message.sum
                    && let Ok(addrs) = list
                        .addrs
                        .iter()
                        .map(NetAddress::from_proto)
                        .collect::<Result<Vec<_>, _>>()
                {
                    for addr in &addrs {
                        assert_eq!(NetAddress::from_proto(&addr.to_proto()).as_ref(), Ok(addr));
                        add(&book, &rules, addr, &peer);
                    }
                }
            }
            // The addresses of a peer, as a message.
            3 => {
                let list: Vec<pb::NetAddress> = (0..1 + c % 8)
                    .map(|i| address(a.wrapping_add(i), b.wrapping_add(i), c).to_proto())
                    .collect();
                for proto in &list {
                    if let Ok(addr) = NetAddress::from_proto(proto) {
                        add(&book, &rules, &addr, &peer);
                    }
                }
            }
            4 => {
                let known = book.has_address(&addr);
                book.mark_good(&id(a));
                if known {
                    assert!(book.is_good(&address(a, b, c)) || !book.has_address(&addr));
                }
            }
            5 => {
                for _ in 0..1 + c % 12 {
                    book.mark_attempt(&addr);
                }
            }
            6 => {
                let known = book.has_address(&addr);
                let ban = if c & 1 == 0 {
                    Duration::from_secs(3600)
                } else {
                    Duration::ZERO
                };
                book.mark_bad(&addr, ban, "fuzz");
                assert!(!book.has_address(&addr), "a bad address stays in the book");
                if known {
                    assert!(book.is_banned(&addr));
                }
                if c & 2 == 2 {
                    book.reinstate_bad_peers();
                    if known && c & 1 == 0 {
                        assert!(book.is_banned(&addr), "a ban of one hour is over");
                    }
                }
            }
            7 => {
                book.remove_address(&addr);
                assert!(!book.has_address(&addr));
            }
            8 => {
                let all = book.get_selection();
                check_selection(&book, &all);
                assert_eq!(all.len(), book.size());
                let biased = book.get_selection_with_bias(usize::from(c));
                check_selection(&book, &biased);
                assert!(biased.len() <= MAX_GET_SELECTION);
                assert!(biased.len() <= book.size());
                assert!(book.is_empty() || !biased.is_empty());
                let message = cap_addresses(&all);
                assert!(message.encoded_len() <= MAX_MSG_SIZE);
            }
            9 => {
                book.set_block_range(&id(a), i64::from(b), i64::from(c));
                book.set_wanted_height(i64::from(c >> 2));
                let _ = book.cannot_serve_wanted(&addr);
                let _ = book.block_range(&id(a));
                let dial = book.dial_selection();
                check_selection(&book, &dial);
                assert!(dial.len() <= book.size());
                let _ = book.need_more_addrs();
            }
            _ => {
                book.save();
                let loaded = AddrBook::new(None, rules.strict);
                loaded.load_from_file(&path).expect("a saved book loads");
                let ids = |b: &AddrBook| -> BTreeSet<String> {
                    b.known_addresses()
                        .iter()
                        .map(|ka| format!("{} {} {:?}", ka.addr, ka.bucket_type, ka.buckets))
                        .collect()
                };
                assert_eq!(ids(&loaded), ids(&book), "the loaded book differs");
                assert_eq!(loaded.size(), book.size());
            }
        }
        check(&book, &rules);
    }
    let _ = std::fs::remove_file(&path);
}

fuzz_target!(|data: &[u8]| run(data));
