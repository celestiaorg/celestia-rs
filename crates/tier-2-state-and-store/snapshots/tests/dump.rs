//! Cross-chain SDK dump reader and its compressed and decoded byte bounds.
#![expect(clippy::unwrap_used, reason = "test fixtures should fail loudly")]

use std::fs;
use std::io::Write as _;
use std::path::Path;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use prost::Message as _;
use snapshots::proto::snapshot_item::Item;
use snapshots::proto::{
    Metadata, Snapshot, SnapshotExtensionMeta, SnapshotExtensionPayload, SnapshotItem,
};
use snapshots::{CHUNK_SIZE, CURRENT_FORMAT, DUMP_DESCRIPTOR_FILE, SnapshotItems};

fn encode(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn write_dump(dir: &Path, bytes: &[u8]) -> Snapshot {
    // Very small chunks split the zlib trailer and item prefixes.
    let mut chunk_hashes = Vec::new();
    for (index, chunk) in bytes.chunks(3).enumerate() {
        fs::write(dir.join(index.to_string()), chunk).unwrap();
        chunk_hashes.push(hash::sha256(chunk).to_vec());
    }
    let snapshot = Snapshot {
        height: 42,
        format: CURRENT_FORMAT,
        chunks: u32::try_from(chunk_hashes.len()).unwrap(),
        hash: hash::sha256(bytes).to_vec(),
        metadata: Some(Metadata { chunk_hashes }),
    };
    fs::write(dir.join(DUMP_DESCRIPTOR_FILE), snapshot.encode_to_vec()).unwrap();
    snapshot
}

fn read(dir: &Path, limit: u64) -> snapshots::Result<Vec<Item>> {
    let mut stream = SnapshotItems::open_dump(dir, 42, limit)?;
    let mut out = Vec::new();
    while let Some(item) = stream.next_item()? {
        out.push(item);
    }
    Ok(out)
}

/// Both SDK trailer encodings must fit the same exact decoded byte budget.
#[test]
fn extensions_survive_both_sdk_trailers_with_an_exact_budget() {
    let items = [
        Item::Extension(SnapshotExtensionMeta {
            name: "wasm".into(),
            format: 1,
        }),
        Item::ExtensionPayload(SnapshotExtensionPayload {
            payload: vec![42; 256],
        }),
    ];
    let mut encoded = Vec::new();
    for item in &items {
        SnapshotItem {
            item: Some(item.clone()),
        }
        .encode_length_delimited(&mut encoded)
        .unwrap();
    }
    let limit = u64::try_from(encoded.len()).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut compressed = encode(&encoded);
    write_dump(dir, &compressed);
    assert_eq!(read(dir, limit).unwrap(), items);
    assert!(read(dir, limit - 1).is_err());

    write_dump(dir, &compressed[..compressed.len() - 1]);
    assert!(read(dir, limit).is_err());
    compressed.extend_from_within(compressed.len() - 4..);
    write_dump(dir, &compressed);
    assert_eq!(read(dir, limit).unwrap(), items);
    compressed.push(0);
    write_dump(dir, &compressed);
    assert!(read(dir, limit).is_err());
}

/// A valid per-chunk hash cannot stand in for a correct dump descriptor.
#[test]
fn validates_the_descriptor_and_concatenation_even_when_each_chunk_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let snapshot = write_dump(dir, &encode(&[]));
    assert!(read(dir, 1).unwrap().is_empty());
    assert!(SnapshotItems::open_dump(dir, 41, 1).is_err());
    let save = |s: &Snapshot| {
        fs::write(dir.join(DUMP_DESCRIPTOR_FILE), s.encode_to_vec()).unwrap();
    };
    let mut bad = snapshot.clone();
    bad.hash[0] ^= 1;
    save(&bad);
    assert!(
        read(dir, 1)
            .unwrap_err()
            .to_string()
            .contains("snapshot hash")
    );
    bad = snapshot.clone();
    bad.metadata.as_mut().unwrap().chunk_hashes[0].pop();
    save(&bad);
    assert!(SnapshotItems::open_dump(dir, 42, 1).is_err());
    bad = snapshot.clone();
    bad.chunks = u32::MAX;
    save(&bad);
    assert!(SnapshotItems::open_dump(dir, 42, 1).is_err());
    save(&snapshot);
    fs::write(dir.join("0"), [0; 3]).unwrap();
    assert!(read(dir, 1).unwrap_err().to_string().contains("chunk 0"));
}

/// Check size limits before accepting a length from disk or from the item stream.
#[test]
fn refuses_oversized_files_and_overflowing_item_lengths() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut prefix = [0x80; 10];
    prefix[9] = 2;
    write_dump(dir, &encode(&prefix));
    assert!(read(dir, 20).unwrap_err().to_string().contains("overflow"));

    let chunk = fs::File::create(dir.join("0")).unwrap();
    chunk
        .set_len(u64::try_from(CHUNK_SIZE).unwrap() + 1)
        .unwrap();
    assert!(read(dir, 20).unwrap_err().to_string().contains("file size"));
    let descriptor = fs::File::create(dir.join(DUMP_DESCRIPTOR_FILE)).unwrap();
    descriptor.set_len((1 << 20) + 1).unwrap();
    assert!(SnapshotItems::open_dump(dir, 42, 1).is_err());
}

/// Only regular chunk files belong to a dump, even when the contents match.
#[cfg(unix)]
#[test]
fn rejects_symlinks_even_when_the_target_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_dump(dir, &encode(&[]));
    let chunk = dir.join("0");
    let target = dir.join("original");
    fs::rename(&chunk, &target).unwrap();
    std::os::unix::fs::symlink(target, chunk).unwrap();
    assert!(read(dir, 1).unwrap_err().to_string().contains("regular"));
}

/// Serving a dump uses the same bounds and checksums as importing it.
#[test]
fn serves_only_chunks_named_and_authenticated_by_the_descriptor() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let bytes = encode(&[]);
    let descriptor = write_dump(dir, &bytes);
    let snapshot = snapshots::Snapshot::open_dump(dir, 42).unwrap();
    assert_eq!(snapshot.to_proto(), descriptor);
    snapshot.validate_dump().unwrap();
    snapshot.verify_chunk(0, &bytes[..3]).unwrap();
    assert!(snapshot.verify_chunk(0, b"changed").is_err());
    for invalid in [&[][..], &vec![0; CHUNK_SIZE + 1]] {
        assert!(matches!(
            snapshot.verify_chunk(0, invalid),
            Err(snapshots::Error::ChunkHashMismatch(0))
        ));
    }
    assert!(snapshot.verify_chunk(snapshot.chunks, &bytes[..3]).is_err());
    assert_eq!(snapshot.read_chunk(dir, 0).unwrap().unwrap(), bytes[..3]);

    fs::write(dir.join(snapshot.chunks.to_string()), b"extra").unwrap();
    assert!(snapshot.read_chunk(dir, snapshot.chunks).unwrap().is_none());
    fs::write(dir.join("0"), b"changed").unwrap();
    assert!(snapshot.read_chunk(dir, 0).is_err());
    fs::remove_file(dir.join("0")).unwrap();
    assert!(snapshot.read_chunk(dir, 0).unwrap().is_none());

    let mut offer = snapshot;
    offer.chunks = 16_385;
    offer.chunk_hashes = vec![vec![0; 32]; 16_385];
    assert!(offer.validate_dump().is_err());
}

/// A valid first member cannot hide another payload or bypass the decoded size bound.
#[test]
fn gzip_extension_requires_one_complete_nonempty_member_within_budget() {
    use flate2::write::GzEncoder;
    use snapshots::decode_gzip_extension;

    let gzip = |bytes: &[u8]| {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    };
    let member = gzip(b"code");
    assert_eq!(decode_gzip_extension(&member, 4).unwrap(), b"code");
    assert!(decode_gzip_extension(&member, 3).is_err());
    assert!(decode_gzip_extension(&gzip(&[]), 4).is_err());
    assert!(decode_gzip_extension(&member[..member.len() - 1], 4).is_err());
    let mut corrupt = member.clone();
    let crc = corrupt.len() - 8;
    corrupt[crc] ^= 1;
    assert!(decode_gzip_extension(&corrupt, 4).is_err());
    let mut extra = member.clone();
    extra.push(0);
    assert!(decode_gzip_extension(&extra, 4).is_err());
    let joined = [member.as_slice(), member.as_slice()].concat();
    assert!(decode_gzip_extension(&joined, 8).is_err());
}
