//! Decodes changeset files that the Go recorder's encoder wrote
//! (`celestiaorg/cosmos-sdk` `store/changeset/format.go`, see
//! `tests/fixtures/go/README.md`).

#![expect(
    clippy::expect_used,
    reason = "test code: a failed expect is a test failure"
)]

use std::path::{Path, PathBuf};

use changeset::{Block, FileReader, ReadError, StoreType, list_files, stream};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/go")
}

fn read_all(path: &Path) -> Vec<Block> {
    let mut r = FileReader::open(path).expect("open");
    let mut out = Vec::new();
    while let Some(b) = r.next_block().expect("block") {
        out.push(b);
    }
    out
}

fn check_blocks(blocks: &[Block]) {
    assert_eq!(blocks.len(), 3);

    let b1 = &blocks[0];
    assert_eq!(b1.height, 1);
    assert_eq!(b1.initial_version, 1);
    let manifest = b1.manifest.as_ref().expect("manifest");
    let decls: Vec<(&str, StoreType)> =
        manifest.iter().map(|d| (d.name.as_str(), d.kind)).collect();
    assert_eq!(
        decls,
        [
            ("acc", StoreType::Iavl),
            ("bank", StoreType::Iavl),
            ("mem_capability", StoreType::Memory),
            ("transient_params", StoreType::Transient),
        ]
    );
    assert!(b1.upgrade.is_none());
    assert!(!b1.store_v1);
    assert!(!b1.upgrade_at_load);
    assert_eq!(b1.stores.len(), 2);
    assert_eq!(b1.stores[0].name, "acc");
    assert_eq!(b1.stores[0].ops.len(), 2);
    assert_eq!(
        b1.stores[0].ops[0],
        changeset::Op::Set(b"a".to_vec(), b"1".to_vec())
    );
    assert_eq!(
        b1.stores[0].ops[1],
        changeset::Op::Set(b"b".to_vec(), Vec::new())
    );
    assert_eq!(
        b1.stores[1].ops[0],
        changeset::Op::Set(vec![1, 2], b"x".to_vec())
    );
    assert_eq!(b1.app_hash, vec![0xAB; 32]);
    let infos = b1.store_infos.as_ref().expect("store infos");
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[1].name, "bank");
    assert_eq!(infos[1].version, 1);
    assert_eq!(infos[1].hash, vec![2; 32]);
    assert_eq!(b1.num_ops(), 3);

    let b2 = &blocks[1];
    assert_eq!(b2.height, 2);
    assert!(b2.manifest.is_none());
    let u = b2.upgrade.as_ref().expect("upgrade");
    assert_eq!(u.added, ["blob"]);
    assert_eq!(u.deleted, ["bank"]);
    assert!(u.renamed.is_empty());
    assert_eq!(b2.stores[0].ops[0], changeset::Op::Delete(b"a".to_vec()));
    assert!(b2.store_infos.is_none());

    let b3 = &blocks[2];
    assert!(b3.store_v1);
    assert!(b3.upgrade_at_load);
    let u = b3.upgrade.as_ref().expect("upgrade");
    assert_eq!(u.renamed, [("old".to_owned(), "new".to_owned())]);
    assert!(b3.app_hash.is_empty());
    assert!(b3.stores.is_empty());
}

#[test]
fn decodes_go_file() {
    check_blocks(&read_all(&fixtures().join("cs-000000000001.bin")));
}

#[test]
fn decodes_go_zstd_file() {
    check_blocks(&read_all(&fixtures().join("cs-000000000001.bin.zst")));
}

#[test]
fn truncated_last_frame_ends_the_file() {
    let mut r = FileReader::open(&fixtures().join("truncated.bin")).expect("open");
    assert_eq!(r.next_block().expect("b1").map(|b| b.height), Some(1));
    assert_eq!(r.next_block().expect("b2").map(|b| b.height), Some(2));
    assert!(matches!(r.next_block(), Err(ReadError::Truncated)));
}

#[test]
fn corrupt_frame_before_the_end_is_an_error() {
    let mut raw = std::fs::read(fixtures().join("cs-000000000001.bin")).expect("read");
    // flip a payload byte of the first frame (magic 6 + header 8)
    raw[6 + 8 + 2] ^= 0xFF;
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().join("cs-1.bin");
    std::fs::write(&p, raw).expect("write");
    let mut r = FileReader::open(&p).expect("open");
    assert!(matches!(r.next_block(), Err(ReadError::Corrupt(_))));
}

#[test]
fn bad_magic_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().join("cs-1.bin");
    std::fs::write(&p, b"CSET2\n").expect("write");
    assert!(FileReader::open(&p).is_err());
}

#[test]
fn encoder_round_trips_go_bytes() {
    let raw = std::fs::read(fixtures().join("cs-000000000001.bin")).expect("read");
    let blocks = read_all(&fixtures().join("cs-000000000001.bin"));
    let mut out = changeset::FILE_MAGIC.to_vec();
    for b in &blocks {
        changeset::write_frame(&mut out, &changeset::encode_block(b)).expect("frame");
    }
    assert_eq!(out, raw);
}

#[test]
fn list_files_orders_by_height_and_prefers_zst() {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in [
        "cs-000000000010.bin",
        "cs-000000000001.bin",
        "cs-000000000001.bin.zst",
        "cs-000000000010-2.bin",
        "cs-000000000005.bin.zst.tmp",
        "notes.txt",
    ] {
        std::fs::write(dir.path().join(name), b"").expect("write");
    }
    let names: Vec<String> = list_files(dir.path())
        .expect("list")
        .iter()
        .map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        names,
        [
            "cs-000000000001.bin.zst",
            "cs-000000000010.bin",
            "cs-000000000010-2.bin"
        ]
    );
}

#[test]
fn stream_from_mid_file_carries_the_manifest_after_the_upgrade() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::copy(
        fixtures().join("cs-000000000001.bin"),
        dir.path().join("cs-000000000001.bin"),
    )
    .expect("copy");
    let mut seen = Vec::new();
    stream(dir.path(), 2, |b| {
        seen.push((b.height, b.manifest.clone()));
        Ok(())
    })
    .expect("stream");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, 2);
    // the pre-block set of height 2 is height 1's manifest
    let names: Vec<String> = seen[0]
        .1
        .as_ref()
        .expect("manifest")
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(names, ["acc", "bank", "mem_capability", "transient_params"]);
    assert!(seen[1].1.is_none());
}

#[test]
fn stream_refuses_a_gap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let blocks = read_all(&fixtures().join("cs-000000000001.bin"));
    let mut out = changeset::FILE_MAGIC.to_vec();
    for b in [&blocks[0], &blocks[2]] {
        changeset::write_frame(&mut out, &changeset::encode_block(b)).expect("frame");
    }
    std::fs::write(dir.path().join("cs-000000000001.bin"), out).expect("write");
    let err = stream(dir.path(), 0, |_| Ok(())).expect_err("gap");
    assert!(err.to_string().contains("gap"), "{err}");
}
