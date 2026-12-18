//! The applier against a reference multi-store built with the same
//! semantics by hand.

#![expect(
    clippy::expect_used,
    reason = "test code: a failed expect is a test failure"
)]

use std::sync::Arc;

use changeset::applier::{Applier, ApplyError, Options};
use changeset::{Block, Op, StoreDecl, StoreOps, StoreType, Upgrade};
use multistore::kvdb::{KvBackend, MemBackend};
use multistore::{StoreKind, StoreOptions};

fn decl(name: &str, kind: StoreType) -> StoreDecl {
    StoreDecl {
        name: name.to_owned(),
        kind,
    }
}

fn set(k: &str, v: &str) -> Op {
    Op::Set(k.as_bytes().to_vec(), v.as_bytes().to_vec())
}

fn ops(name: &str, ops: Vec<Op>) -> StoreOps {
    StoreOps {
        name: name.to_owned(),
        ops,
    }
}

fn genesis_manifest() -> Vec<StoreDecl> {
    vec![
        decl("acc", StoreType::Iavl),
        decl("bank", StoreType::Iavl),
        decl("mem_capability", StoreType::Memory),
        decl("transient_params", StoreType::Transient),
    ]
}

/// Block 1 (cosmos-sdk v0.46): genesis writes in two stores.
fn block1() -> Block {
    Block {
        height: 1,
        manifest: Some(genesis_manifest()),
        stores: vec![
            ops("acc", vec![set("b", "2"), set("a", "1"), set("c", "3")]),
            ops("bank", vec![set("supply", "100")]),
        ],
        ..Block::default()
    }
}

/// Block 2 (cosmos-sdk v0.46): an upgrade inside Commit adds `blob` and
/// deletes `bank` (its keys deleted first).
fn block2() -> Block {
    Block {
        height: 2,
        upgrade: Some(Upgrade {
            added: vec!["blob".to_owned()],
            deleted: vec!["bank".to_owned()],
            renamed: vec![],
        }),
        stores: vec![
            ops("acc", vec![Op::Delete(b"a".to_vec()), set("d", "4")]),
            ops("bank", vec![Op::Delete(b"supply".to_vec())]),
            ops("blob", vec![set("params", "x")]),
        ],
        ..Block::default()
    }
}

/// Block 3: the first cosmos-sdk v0.50 block; its upgrade at load adds
/// `consensus`. Memory stores leave the commit info.
fn block3() -> Block {
    Block {
        height: 3,
        store_v1: true,
        upgrade_at_load: true,
        manifest: Some(vec![
            decl("acc", StoreType::Iavl),
            decl("blob", StoreType::Iavl),
            decl("mem_capability", StoreType::Memory),
            decl("transient_params", StoreType::Transient),
        ]),
        upgrade: Some(Upgrade {
            added: vec!["consensus".to_owned()],
            deleted: vec![],
            renamed: vec![],
        }),
        stores: vec![
            ops("acc", vec![set("e", "5")]),
            ops("consensus", vec![set("params", "y")]),
        ],
        ..Block::default()
    }
}

/// The app hashes of blocks 1 to 3, from a multi-store driven by hand.
fn reference_hashes() -> Vec<Vec<u8>> {
    let mut ms = multistore::Store::new();
    ms.mount_store("acc", StoreKind::Iavl).expect("mount");
    ms.mount_store("bank", StoreKind::Iavl).expect("mount");
    ms.mount_store("mem_capability", StoreKind::Memory)
        .expect("mount");
    for (k, v) in [("b", "2"), ("a", "1"), ("c", "3")] {
        let acc = ms.get_store_mut("acc").expect("acc");
        acc.set(k.into(), v.into()).expect("set");
    }
    let bank = ms.get_store_mut("bank").expect("bank");
    bank.set(b"supply".to_vec(), b"100".to_vec()).expect("set");
    let h1 = ms.commit().expect("commit").hash.to_vec();

    let acc = ms.get_store_mut("acc").expect("acc");
    acc.delete(b"a").expect("delete");
    acc.set(b"d".to_vec(), b"4".to_vec()).expect("set");
    let bank = ms.get_store_mut("bank").expect("bank");
    bank.delete(b"supply").expect("delete");
    ms.mount_iavl_store_at_v019("blob", 2).expect("blob");
    let blob = ms.get_store_mut("blob").expect("blob");
    blob.set(b"params".to_vec(), b"x".to_vec()).expect("set");
    ms.remove_store("bank").expect("remove");
    let h2 = ms.commit().expect("commit").hash.to_vec();

    ms.unmount_store("mem_capability").expect("unmount");
    ms.mount_store_at("consensus", StoreKind::Iavl, 3)
        .expect("consensus");
    let acc = ms.get_store_mut("acc").expect("acc");
    acc.set(b"e".to_vec(), b"5".to_vec()).expect("set");
    let c = ms.get_store_mut("consensus").expect("consensus");
    c.set(b"params".to_vec(), b"y".to_vec()).expect("set");
    let h3 = ms.commit().expect("commit").hash.to_vec();
    vec![h1, h2, h3]
}

fn mem() -> Arc<dyn KvBackend> {
    Arc::new(MemBackend::new())
}

fn open(db: &Arc<dyn KvBackend>) -> Applier {
    Applier::open(Arc::clone(db), StoreOptions::default(), Options::default()).expect("open")
}

fn with_recorded(mut b: Block, hash: &[u8]) -> Block {
    b.app_hash = hash.to_vec();
    b
}

#[test]
fn applies_v046_upgrade_and_v050_handover_and_matches_the_reference() {
    let want = reference_hashes();
    let db = mem();
    let mut a = open(&db);
    for (b, h) in [block1(), block2(), block3()].into_iter().zip(&want) {
        let id = a.apply(&with_recorded(b, h), Some(h)).expect("apply");
        assert_eq!(id.hash.as_slice(), h.as_slice());
    }
    assert_eq!(a.latest(), 3);
    let info = a.store().last_commit_info().expect("info").clone();
    let names: Vec<&str> = info.store_infos.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["acc", "blob", "consensus"]);
    assert_eq!(a.stats().verified, 3);
}

#[test]
fn v046_commit_info_lists_memory_stores_but_not_deleted_ones() {
    let want = reference_hashes();
    let db = mem();
    let mut a = open(&db);
    a.apply(&with_recorded(block1(), &want[0]), Some(&want[0]))
        .expect("1");
    a.apply(&with_recorded(block2(), &want[1]), Some(&want[1]))
        .expect("2");
    let info = a.store().last_commit_info().expect("info");
    let names: Vec<&str> = info.store_infos.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["acc", "blob", "mem_capability"]);
}

#[test]
fn a_mismatch_writes_nothing() {
    let want = reference_hashes();
    let db = mem();
    let mut a = open(&db);
    let wrong = vec![7u8; 32];
    let err = a
        .apply(&with_recorded(block1(), &want[0]), Some(&wrong))
        .expect_err("mismatch");
    assert!(
        matches!(err, ApplyError::Mismatch { height: 1, .. }),
        "{err}"
    );
    drop(a);
    let a = open(&db);
    assert_eq!(a.latest(), 0);
}

#[test]
fn the_recorded_hash_must_agree_with_the_trusted_one() {
    let want = reference_hashes();
    let mut a = open(&mem());
    let err = a
        .apply(&with_recorded(block1(), &[9u8; 32]), Some(&want[0]))
        .expect_err("recorded mismatch");
    assert!(matches!(err, ApplyError::Mismatch { .. }), "{err}");
}

#[test]
fn a_height_without_a_trusted_hash_is_not_applied() {
    let want = reference_hashes();
    let db = mem();
    let mut a = open(&db);
    let err = a
        .apply(&with_recorded(block1(), &want[0]), None)
        .expect_err("no trusted hash");
    assert!(matches!(err, ApplyError::NoTrustedHash(1)), "{err}");
    assert_eq!(a.latest(), 0);
}

#[test]
fn allow_unverified_checks_the_recorded_hash() {
    let want = reference_hashes();
    let db = mem();
    let mut a = Applier::open(
        Arc::clone(&db),
        StoreOptions::default(),
        Options {
            allow_unverified: true,
        },
    )
    .expect("open");
    a.apply(&with_recorded(block1(), &want[0]), None)
        .expect("recorded hash matches");
    assert_eq!(a.stats().recorded_only, 1);
    let err = a
        .apply(&with_recorded(block2(), &[1u8; 32]), None)
        .expect_err("recorded mismatch");
    assert!(
        matches!(err, ApplyError::Mismatch { height: 2, .. }),
        "{err}"
    );
}

#[test]
fn resumes_on_a_reopened_database() {
    let want = reference_hashes();
    let db = mem();
    {
        let mut a = open(&db);
        a.apply(&with_recorded(block1(), &want[0]), Some(&want[0]))
            .expect("1");
    }
    let mut a = open(&db);
    assert_eq!(a.latest(), 1);
    // the stream gives the first block it delivers a manifest
    let mut b2 = with_recorded(block2(), &want[1]);
    b2.manifest = Some(genesis_manifest());
    a.apply(&b2, Some(&want[1])).expect("2");
    a.apply(&with_recorded(block3(), &want[2]), Some(&want[2]))
        .expect("3");
}

#[test]
fn refuses_a_height_out_of_order() {
    let want = reference_hashes();
    let mut a = open(&mem());
    let err = a
        .apply(&with_recorded(block2(), &want[1]), Some(&want[1]))
        .expect_err("first block must be 1");
    assert!(matches!(err, ApplyError::Invalid(_)), "{err}");
}

#[test]
fn refuses_ops_for_a_store_that_is_not_mounted() {
    let mut a = open(&mem());
    let mut b = block1();
    b.stores.push(ops("zzz", vec![set("k", "v")]));
    let err = a.apply(&b, Some(&[0u8; 32])).expect_err("unknown store");
    assert!(matches!(err, ApplyError::Invalid(_)), "{err}");
}

#[test]
fn refuses_renames() {
    let want = reference_hashes();
    let mut a = open(&mem());
    a.apply(&with_recorded(block1(), &want[0]), Some(&want[0]))
        .expect("1");
    let mut b = block2();
    b.upgrade = Some(Upgrade {
        added: vec![],
        deleted: vec![],
        renamed: vec![("bank".to_owned(), "bank2".to_owned())],
    });
    let err = a.apply(&b, Some(&[0u8; 32])).expect_err("rename");
    assert!(matches!(err, ApplyError::Invalid(_)), "{err}");
}

#[test]
fn a_v050_manifest_without_a_store_drops_it() {
    let want = reference_hashes();
    let db = mem();
    let mut a = open(&db);
    for (b, h) in [block1(), block2(), block3()].into_iter().zip(&want) {
        a.apply(&with_recorded(b, h), Some(h)).expect("apply");
    }
    // a new process mounts acc and consensus only (blob unmounted)
    let b4 = Block {
        height: 4,
        store_v1: true,
        manifest: Some(vec![
            decl("acc", StoreType::Iavl),
            decl("consensus", StoreType::Iavl),
        ]),
        stores: vec![ops("acc", vec![set("f", "6")])],
        ..Block::default()
    };
    let mut ms = multistore::Store::new();
    for n in ["acc", "consensus"] {
        ms.mount_store(n, StoreKind::Iavl).expect("mount");
    }
    // only the store names and root hashes enter the app hash
    let acc_root = {
        let acc = a.store().get_store("acc").expect("acc");
        let mut t = acc.clone();
        t.set(b"f".to_vec(), b"6".to_vec()).expect("set");
        t.root_hash()
    };
    let cons_root = a.store().get_store("consensus").expect("c").root_hash();
    let want4 = multistore::commit_info_hash(&[
        multistore::StoreInfo {
            name: "acc".to_owned(),
            commit_id: Some(multistore::CommitId {
                version: 4,
                hash: acc_root,
            }),
        },
        multistore::StoreInfo {
            name: "consensus".to_owned(),
            commit_id: Some(multistore::CommitId {
                version: 4,
                hash: cons_root,
            }),
        },
    ])
    .expect("hash")
    .to_vec();
    a.apply(&with_recorded(b4, &want4), Some(&want4))
        .expect("4");
    let info = a.store().last_commit_info().expect("info");
    let names: Vec<&str> = info.store_infos.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["acc", "consensus"]);
}

#[test]
fn the_first_v050_block_drops_memory_stores_without_a_manifest() {
    let want = reference_hashes();
    let mut a = open(&mem());
    a.apply(&with_recorded(block1(), &want[0]), Some(&want[0]))
        .expect("1");
    a.apply(&with_recorded(block2(), &want[1]), Some(&want[1]))
        .expect("2");
    let mut b3 = with_recorded(block3(), &want[2]);
    b3.manifest = None;
    a.apply(&b3, Some(&want[2])).expect("3");
}
