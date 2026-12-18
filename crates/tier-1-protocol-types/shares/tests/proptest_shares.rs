//! Property tests for share splitting and parsing.
//!
//! The share layout is checked byte by byte with a decoder written here
//! from the share format specification, so that a splitter and a parser
//! that are wrong in the same way do not pass.

#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use std::collections::BTreeMap;

use proptest::prelude::*;
use prost::Message as _;
use shares::{
    Blob, CompactShareSplitter, Error, IndexWrapper, InfoByte, NAMESPACE_SIZE, Namespace,
    PAY_FOR_BLOB_NAMESPACE, PRIMARY_RESERVED_PADDING_NAMESPACE, ReservedBytes, SHARE_SIZE, Share,
    ShareRange, SparseShareSplitter, TAIL_PADDING_NAMESPACE, TX_NAMESPACE,
    get_share_range_for_namespace, marshal_delimited_tx, namespace_padding_share,
    namespace_padding_shares, parse_blobs, parse_txs, reserved_padding_shares, split_blobs,
    split_txs, tail_padding_shares,
};

/// Bytes of a sparse share before the data: namespace and info byte.
const SPARSE_HEADER: usize = NAMESPACE_SIZE + 1;
/// Bytes of a compact share before the data: namespace, info byte and the
/// reserved bytes.
const COMPACT_HEADER: usize = NAMESPACE_SIZE + 1 + 4;
const SEQUENCE_LEN: usize = 4;
const SIGNER: usize = 20;

/// A user namespace from a small set, so that blobs share namespaces.
fn user_namespace() -> impl Strategy<Value = Namespace> {
    (1u8..6, 0u8..3).prop_map(|(a, b)| Namespace::new_v0(&[a, b]).expect("valid namespace"))
}

/// A data length near the share boundaries, or a short one.
fn data_len(first: usize, continuation: usize) -> impl Strategy<Value = usize> {
    prop_oneof![
        2 => 1usize..40,
        3 => (0usize..4, 0usize..5).prop_map(move |(shares, delta)| {
            (first + shares * continuation + delta).saturating_sub(2).max(1)
        }),
        1 => 1usize..2000,
    ]
}

fn bytes(len: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), len)
}

fn blob() -> impl Strategy<Value = Blob> {
    prop_oneof![
        (user_namespace(), data_len(478, 482).prop_flat_map(bytes))
            .prop_map(|(ns, data)| Blob::new_v0(ns, data).expect("valid v0 blob")),
        (
            user_namespace(),
            data_len(458, 482).prop_flat_map(bytes),
            any::<[u8; 20]>()
        )
            .prop_map(|(ns, data, signer)| Blob::new_v1(ns, data, signer).expect("valid v1 blob")),
    ]
}

fn tx() -> impl Strategy<Value = Vec<u8>> {
    data_len(474, 478).prop_flat_map(bytes)
}

/// The protobuf shape of Go's `IndexWrapper`.
#[derive(Clone, PartialEq, prost::Message)]
struct WrapperProto {
    #[prost(bytes = "vec", tag = "1")]
    tx: Vec<u8>,
    #[prost(uint32, repeated, tag = "2")]
    share_indexes: Vec<u32>,
    #[prost(string, tag = "3")]
    type_id: String,
}

/// The number of shares for `len` bytes when the first share holds `first`
/// bytes and each other share `continuation` bytes.
fn shares_needed(len: usize, first: usize, continuation: usize) -> usize {
    if len <= first {
        1
    } else {
        1 + (len - first).div_ceil(continuation)
    }
}

/// Checks the layout of the shares of one blob and returns its data region
/// (the data and the zero padding).
fn decode_blob_shares(blob: &Blob, shares: &[Share]) -> Result<Vec<u8>, TestCaseError> {
    let mut content = Vec::new();
    for (i, share) in shares.iter().enumerate() {
        let raw = share.as_bytes();
        prop_assert_eq!(&raw[..NAMESPACE_SIZE], blob.namespace.as_bytes().as_slice());
        let first = i == 0;
        prop_assert_eq!(
            raw[NAMESPACE_SIZE],
            (blob.share_version << 1) | u8::from(first)
        );
        let mut at = SPARSE_HEADER;
        if first {
            let len = u32::try_from(blob.data.len()).unwrap();
            prop_assert_eq!(
                raw[at..at + SEQUENCE_LEN].to_vec(),
                len.to_be_bytes().to_vec()
            );
            at += SEQUENCE_LEN;
            if let Some(signer) = blob.signer {
                prop_assert_eq!(&raw[at..at + SIGNER], signer.as_slice());
                at += SIGNER;
            }
        }
        content.extend_from_slice(&raw[at..]);
    }
    Ok(content)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Blobs split into shares and parse back to the same blobs. Each blob
    /// takes the number of shares the format gives, and each share has the
    /// specified layout: namespace, info byte, sequence length and signer
    /// in the first share, the data in order, zero padding at the end.
    /// Namespace padding between blobs is skipped by the parser.
    #[test]
    fn blobs_round_trip_through_shares(
        blobs in proptest::collection::vec((blob(), 0usize..3), 0..6),
    ) {
        let mut splitter = SparseShareSplitter::new();
        let mut expected_count = 0;
        for (blob, padding) in &blobs {
            let before = splitter.count();
            splitter.write(blob).unwrap();
            let first = if blob.signer.is_some() { 458 } else { 478 };
            let count = shares_needed(blob.data.len(), first, 482);
            prop_assert_eq!(splitter.count() - before, count);
            prop_assert_eq!(blob.to_shares().unwrap().len(), count);

            let shares = splitter.export();
            let content = decode_blob_shares(blob, &shares[before..])?;
            prop_assert_eq!(&content[..blob.data.len()], blob.data.as_slice());
            prop_assert!(content[blob.data.len()..].iter().all(|b| *b == 0));

            splitter.write_namespace_padding_shares(*padding).unwrap();
            expected_count += count + padding;
            prop_assert_eq!(splitter.count(), expected_count);
            // Namespace padding: the blob's namespace and share version, a
            // sequence start of length zero, and zeroes.
            for share in &splitter.export()[before + count..] {
                let raw = share.as_bytes();
                prop_assert_eq!(&raw[..NAMESPACE_SIZE], blob.namespace.as_bytes().as_slice());
                prop_assert_eq!(raw[NAMESPACE_SIZE], (blob.share_version << 1) | 1);
                prop_assert!(raw[SPARSE_HEADER..].iter().all(|b| *b == 0));
            }
        }

        let shares = splitter.export();
        let only_blobs: Vec<Blob> = blobs.iter().map(|(blob, _)| blob.clone()).collect();
        prop_assert_eq!(&parse_blobs(&shares).unwrap(), &only_blobs);
        // Without padding, `split_blobs` is the plain concatenation.
        let plain = split_blobs(&only_blobs).unwrap();
        prop_assert_eq!(&parse_blobs(&plain).unwrap(), &only_blobs);
        let concatenated: Vec<Share> = only_blobs
            .iter()
            .flat_map(|blob| blob.to_shares().unwrap())
            .collect();
        prop_assert_eq!(plain, concatenated);
    }

    /// Padding shares of every kind parse to no blob, and a blob sequence
    /// that lost its last share is rejected.
    #[test]
    fn padding_is_skipped_and_truncation_is_rejected(
        blob in blob(),
        reserved in 0usize..3,
        tail in 0usize..3,
    ) {
        let mut shares = reserved_padding_shares(reserved);
        let blob_shares = blob.to_shares().unwrap();
        shares.extend(blob_shares.iter().cloned());
        shares.extend(tail_padding_shares(tail));
        prop_assert_eq!(parse_blobs(&shares).unwrap(), vec![blob.clone()]);

        for share in reserved_padding_shares(1).iter().chain(&tail_padding_shares(1)) {
            prop_assert_eq!(share.is_padding(), Ok(true));
            prop_assert_eq!(share.sequence_len(), Ok(Some(0)));
        }
        prop_assert_eq!(
            reserved_padding_shares(1)[0].namespace(),
            Ok(PRIMARY_RESERVED_PADDING_NAMESPACE)
        );
        prop_assert_eq!(tail_padding_shares(1)[0].namespace(), Ok(TAIL_PADDING_NAMESPACE));

        if blob_shares.len() > 1 {
            let truncated = &blob_shares[..blob_shares.len() - 1];
            prop_assert_eq!(parse_blobs(truncated), Err(Error::InvalidSequenceLen));
            // The rest of a sequence without its start is rejected too.
            prop_assert_eq!(parse_blobs(&blob_shares[1..]), Err(Error::InvalidSparseShare));
        }
    }

    /// Transactions written to compact shares parse back in order. The
    /// first share has the total length of the length-prefixed stream. The
    /// reserved bytes of each share give the offset of the first unit that
    /// starts in that share, or zero. The share range of a transaction is
    /// the shares its bytes are in.
    #[test]
    fn txs_round_trip_through_compact_shares(
        txs in proptest::collection::vec(tx(), 1..8),
        pfb in any::<bool>(),
    ) {
        let namespace = if pfb { PAY_FOR_BLOB_NAMESPACE } else { TX_NAMESPACE };
        let mut splitter = CompactShareSplitter::new(namespace, 0).unwrap();
        // The byte stream and where each unit starts and ends in it.
        let mut stream = Vec::new();
        let mut spans = Vec::new();
        for tx in &txs {
            splitter.write_tx(tx).unwrap();
            let start = stream.len();
            // The length as an unsigned varint: seven bits per byte, low
            // bits first, the high bit set on all bytes but the last.
            let mut len = tx.len();
            while len >= 0x80 {
                stream.push(u8::try_from(len % 0x80).unwrap() + 0x80);
                len /= 0x80;
            }
            stream.push(u8::try_from(len).unwrap());
            stream.extend_from_slice(tx);
            spans.push((start, stream.len()));
            prop_assert_eq!(&marshal_delimited_tx(tx)[..], &stream[start..]);
            prop_assert_eq!(splitter.count(), shares_needed(stream.len(), 474, 478));
        }
        let shares = splitter.export().unwrap();
        prop_assert_eq!(shares.len(), shares_needed(stream.len(), 474, 478));
        prop_assert_eq!(&splitter.export().unwrap(), &shares, "export is repeatable");
        prop_assert_eq!(&parse_txs(&shares).unwrap(), &txs);

        // The stream offset of the first data byte of share `i`.
        let share_start = |i: usize| if i == 0 { 0 } else { 474 + (i - 1) * 478 };
        let share_of = |offset: usize| if offset < 474 { 0 } else { 1 + (offset - 474) / 478 };

        let mut content = Vec::new();
        for (i, share) in shares.iter().enumerate() {
            let raw = share.as_bytes();
            prop_assert_eq!(&raw[..NAMESPACE_SIZE], namespace.as_bytes().as_slice());
            prop_assert_eq!(raw[NAMESPACE_SIZE], u8::from(i == 0));
            let mut at = SPARSE_HEADER;
            if i == 0 {
                let len = u32::try_from(stream.len()).unwrap();
                prop_assert_eq!(raw[at..at + SEQUENCE_LEN].to_vec(), len.to_be_bytes().to_vec());
                at += SEQUENCE_LEN;
            }
            let data_at = at + 4;
            let first_unit = spans
                .iter()
                .map(|(start, _)| *start)
                .find(|start| share_of(*start) == i);
            let expected_reserved = first_unit.map_or(0, |start| data_at + start - share_start(i));
            let reserved = u32::from_be_bytes(raw[at..data_at].try_into().unwrap());
            prop_assert_eq!(reserved as usize, expected_reserved, "share {}", i);
            content.extend_from_slice(&raw[data_at..]);
        }
        prop_assert_eq!(&content[..stream.len()], stream.as_slice());
        prop_assert!(content[stream.len()..].iter().all(|b| *b == 0));

        // Later equal transactions replace earlier ones in the map.
        let mut expected_ranges = BTreeMap::new();
        for (tx, (start, end)) in txs.iter().zip(&spans) {
            expected_ranges.insert(
                hash::sha256(tx),
                ShareRange::new(share_of(*start), share_of(*end - 1) + 1),
            );
        }
        prop_assert_eq!(&splitter.share_ranges(0).unwrap(), &expected_ranges);
        for range in expected_ranges.values_mut() {
            *range = ShareRange::new(range.start + 7, range.end + 7);
        }
        prop_assert_eq!(&splitter.share_ranges(7).unwrap(), &expected_ranges);
    }

    /// `split_txs` puts index-wrapped transactions in the pay-for-blob
    /// namespace and all others in the transaction namespace, keeps the
    /// order in each, and gives ranges that count the pay-for-blob shares
    /// after the transaction shares. An index wrapper round-trips through
    /// its encoding.
    #[test]
    fn split_txs_separates_wrapped_pfbs(
        txs in proptest::collection::vec(
            (tx(), proptest::option::of(proptest::collection::vec(any::<u32>(), 0..4))),
            0..8,
        ),
    ) {
        let mut all = Vec::new();
        let (mut normal, mut wrapped) = (Vec::new(), Vec::new());
        for (tx, indexes) in txs {
            if let Some(share_indexes) = indexes {
                let wrapper = IndexWrapper::new(tx, share_indexes);
                let encoded = wrapper.encode().unwrap();
                prop_assert_eq!(IndexWrapper::decode(&encoded), Ok(Some(wrapper.clone())));
                // The wire format: fields 1 to 3, with the type ID "INDX".
                // The same fields with another type ID are not a wrapper.
                let mut proto = WrapperProto {
                    tx: wrapper.tx.clone(),
                    share_indexes: wrapper.share_indexes.clone(),
                    type_id: "INDX".to_owned(),
                };
                prop_assert_eq!(&proto.encode_to_vec(), &encoded);
                proto.type_id = "BLOB".to_owned();
                prop_assert_eq!(IndexWrapper::decode(&proto.encode_to_vec()), Ok(None));
                wrapped.push(encoded.clone());
                all.push(encoded);
            } else {
                // Random bytes are not an index wrapper.
                prop_assume!(IndexWrapper::decode(&tx) == Ok(None));
                normal.push(tx.clone());
                all.push(tx);
            }
        }

        let result = split_txs(&all).unwrap();
        prop_assert_eq!(&parse_txs(&result.tx_shares).unwrap(), &normal);
        prop_assert_eq!(&parse_txs(&result.pfb_shares).unwrap(), &wrapped);
        for share in &result.tx_shares {
            prop_assert_eq!(share.namespace(), Ok(TX_NAMESPACE));
        }
        for share in &result.pfb_shares {
            prop_assert_eq!(share.namespace(), Ok(PAY_FOR_BLOB_NAMESPACE));
        }

        // Each range holds the transaction: parsing from the range's first
        // share to the end of that namespace's shares finds it.
        let all_shares: Vec<Share> = result
            .tx_shares
            .iter()
            .chain(&result.pfb_shares)
            .cloned()
            .collect();
        for tx in &all {
            let range = result.share_ranges[&hash::sha256(tx)];
            prop_assert!(range.start < range.end && range.end <= all_shares.len());
            let is_pfb = range.start >= result.tx_shares.len();
            prop_assert_eq!(is_pfb, wrapped.contains(tx));
            prop_assert_eq!(is_pfb, range.end > result.tx_shares.len());
            // The first byte of the transaction's unit is in the first
            // share of the range and its last byte in the last one.
            let mut unit = marshal_delimited_tx(tx);
            let offset = if is_pfb { result.tx_shares.len() } else { 0 };
            let namespace_shares = if is_pfb { &result.pfb_shares } else { &result.tx_shares };
            let mut content = Vec::new();
            for (i, share) in namespace_shares.iter().enumerate() {
                let at = if i == 0 { COMPACT_HEADER + SEQUENCE_LEN } else { COMPACT_HEADER };
                if i + offset >= range.start && i + offset < range.end {
                    content.extend_from_slice(&share.as_bytes()[at..]);
                }
            }
            unit.truncate(content.len());
            prop_assert!(
                content.windows(unit.len()).any(|window| window == unit.as_slice()),
                "range {:?} does not hold the transaction", range
            );
        }
    }

    /// A namespace is valid exactly when it has 29 bytes and either version
    /// 0 with 18 leading zero bytes in the ID, or version 255. Both
    /// constructors agree. The reserved ranges are the namespaces up to
    /// `00..00ff` and from `ff..ff00`.
    #[test]
    fn namespace_validity_and_classes(
        version in prop_oneof![Just(0u8), Just(255u8), any::<u8>()],
        // The ID starts with this many copies of `fill`. 18 zero bytes are
        // the version 0 prefix; 27 or 28 equal bytes reach the reserved
        // ranges.
        prefix in prop_oneof![Just(17usize), Just(18usize), Just(27usize), Just(28usize), 0usize..=28],
        fill in prop_oneof![3 => Just(0u8), 1 => Just(0xffu8)],
        id in any::<[u8; 28]>(),
        last in proptest::option::of(prop_oneof![Just(0u8), Just(0xfeu8), Just(0xffu8)]),
        len in prop_oneof![4 => Just(29usize), 1 => 0usize..40],
    ) {
        let mut raw = vec![version];
        raw.extend(id.iter().enumerate().map(|(i, b)| if i < prefix { fill } else { *b }));
        if let Some(last) = last {
            raw[28] = last;
        }
        raw.resize(len, 0xff);

        // The ends of the reserved ranges are reserved, the namespaces next
        // to them are not.
        for edge in [0u8, 0xff] {
            let mut low = [0u8; 29];
            low[28] = edge;
            prop_assert!(Namespace::from_slice(&low).unwrap().is_primary_reserved());
            low[27] = 1;
            prop_assert!(!Namespace::from_slice(&low).unwrap().is_reserved());
            let mut high = [0xffu8; 29];
            high[28] = edge;
            prop_assert!(Namespace::from_slice(&high).unwrap().is_secondary_reserved());
            high[27] = 0xfe;
            prop_assert!(!Namespace::from_slice(&high).unwrap().is_reserved());
        }

        let valid_len = raw.len() == 29;
        let valid = valid_len
            && (version == 255 || (version == 0 && raw[1..19].iter().all(|b| *b == 0)));
        let result = Namespace::from_slice(&raw);
        prop_assert_eq!(result.is_ok(), valid, "{:?}", &result);
        prop_assert_eq!(Namespace::from_slice_go(&raw).is_ok(), valid);
        match &result {
            Ok(namespace) => {
                prop_assert_eq!(namespace.as_bytes().as_slice(), raw.as_slice());
                prop_assert_eq!(namespace.version(), version);
                prop_assert_eq!(namespace.id().to_vec(), raw[1..].to_vec());
                prop_assert_eq!(Namespace::new(version, namespace.id()), Ok(*namespace));
                prop_assert_eq!(namespace.validate_basic(), Ok(()));

                let mut max_primary = [0u8; 29];
                max_primary[28] = 0xff;
                let mut min_secondary = [0xffu8; 29];
                min_secondary[28] = 0;
                let primary = raw.as_slice() <= max_primary.as_slice();
                let secondary = raw.as_slice() >= min_secondary.as_slice();
                prop_assert_eq!(namespace.is_primary_reserved(), primary);
                prop_assert_eq!(namespace.is_secondary_reserved(), secondary);
                prop_assert_eq!(namespace.is_reserved(), primary || secondary);
            }
            Err(Error::InvalidNamespaceLength { actual, expected }) => {
                prop_assert_eq!((*actual, *expected), (raw.len(), 29));
                prop_assert!(!valid_len);
            }
            Err(Error::InvalidNamespaceVersion { version: reported }) => {
                prop_assert_eq!(*reported, version);
                prop_assert!(version != 0 && version != 255);
            }
            Err(err) => prop_assert_eq!(err, &Error::InvalidNamespaceV0Prefix),
        }
    }

    /// `new_v0` right-aligns up to ten bytes in a version 0 namespace and
    /// rejects more.
    #[test]
    fn v0_namespace_is_right_aligned(sub_id in proptest::collection::vec(any::<u8>(), 0..14)) {
        match Namespace::new_v0(&sub_id) {
            Ok(namespace) => {
                prop_assert!(sub_id.len() <= 10);
                let raw = namespace.as_bytes();
                prop_assert!(raw[..29 - sub_id.len()].iter().all(|b| *b == 0));
                prop_assert_eq!(&raw[29 - sub_id.len()..], sub_id.as_slice());
            }
            Err(err) => {
                prop_assert_eq!(
                    err,
                    Error::InvalidNamespaceIdLength { actual: sub_id.len(), expected: 10 }
                );
                prop_assert!(sub_id.len() > 10);
            }
        }
    }

    /// The info byte is the share version shifted left once plus the
    /// sequence-start bit: every byte parses, and versions above 127 are
    /// rejected. The reserved bytes are a big-endian index below 512.
    #[test]
    fn info_byte_and_reserved_bytes_round_trip(
        byte in any::<u8>(),
        version in any::<u8>(),
        start in any::<bool>(),
        index in prop_oneof![Just(511u32), Just(512u32), 0u32..520, any::<u32>()],
    ) {
        let info = InfoByte::parse(byte).unwrap();
        prop_assert_eq!(info.into_byte(), byte);
        prop_assert_eq!(info.version(), byte >> 1);
        prop_assert_eq!(info.is_sequence_start(), byte & 1 == 1);
        match InfoByte::new(version, start) {
            Ok(info) => {
                prop_assert!(version <= 127);
                prop_assert_eq!(info.into_byte(), (version << 1) | u8::from(start));
                prop_assert_eq!((info.version(), info.is_sequence_start()), (version, start));
            }
            Err(err) => {
                prop_assert!(version > 127);
                prop_assert_eq!(err, Error::InvalidShareVersion { version, max: 127 });
            }
        }

        let encoded = index.to_be_bytes();
        match ReservedBytes::parse(&encoded) {
            Ok(reserved) => {
                prop_assert!(index < 512);
                prop_assert_eq!(reserved.byte_index(), index);
                prop_assert_eq!(reserved.to_bytes(), encoded);
                prop_assert_eq!(ReservedBytes::new(index), Ok(reserved));
            }
            Err(err) => {
                prop_assert!(index >= 512);
                prop_assert_eq!(
                    &err,
                    &Error::InvalidReservedByteIndex { actual: index, max_exclusive: 512 }
                );
                prop_assert_eq!(ReservedBytes::new(index), Err(err));
            }
        }
        prop_assert_eq!(
            ReservedBytes::parse(&encoded[..3]),
            Err(Error::InvalidReservedBytesLength { actual: 3, expected: 4 })
        );
    }

    /// In shares sorted by namespace, the range of a namespace is the
    /// contiguous run of its shares, and it is empty for a namespace that
    /// has no share.
    #[test]
    fn share_range_for_namespace_matches_scan(
        blobs in proptest::collection::vec(blob(), 0..8),
        probe in user_namespace(),
        tail in 0usize..3,
    ) {
        let mut blobs = blobs;
        blobs.sort_by_key(|blob| blob.namespace);
        let mut shares = split_blobs(&blobs).unwrap();
        shares.extend(tail_padding_shares(tail));

        let mut namespaces: Vec<Namespace> = blobs.iter().map(|blob| blob.namespace).collect();
        namespaces.extend([probe, TAIL_PADDING_NAMESPACE, TX_NAMESPACE]);
        for namespace in namespaces {
            let positions: Vec<usize> = shares
                .iter()
                .enumerate()
                .filter(|(_, share)| share.namespace() == Ok(namespace))
                .map(|(i, _)| i)
                .collect();
            let expected = match (positions.first(), positions.last()) {
                (Some(first), Some(last)) => ShareRange::new(*first, last + 1),
                _ => ShareRange::empty(),
            };
            prop_assert_eq!(get_share_range_for_namespace(&shares, namespace), Ok(expected));
        }
    }

    /// The accessors and both parsers return a value or an error for any
    /// 512 bytes: they do not panic. A share round-trips through its bytes,
    /// and only 512 bytes make a share.
    #[test]
    fn arbitrary_shares_do_not_panic(
        shares in proptest::collection::vec(
            (
                prop_oneof![
                    user_namespace(),
                    Just(TX_NAMESPACE),
                    Just(PAY_FOR_BLOB_NAMESPACE),
                    Just(TAIL_PADDING_NAMESPACE),
                    any::<[u8; 29]>().prop_map(Namespace::from_bytes_unchecked),
                ],
                0u8..8,
                proptest::collection::vec(any::<u8>(), 0..32),
                any::<u8>(),
            ),
            1..5,
        ),
        len in prop_oneof![Just(SHARE_SIZE), 0usize..600],
    ) {
        let shares: Vec<Share> = shares
            .into_iter()
            .map(|(namespace, info, head, fill)| {
                let mut raw = namespace.as_bytes().to_vec();
                raw.push(info);
                raw.extend(head);
                raw.resize(SHARE_SIZE, fill);
                Share::from_slice(&raw).unwrap()
            })
            .collect();
        for share in &shares {
            let _ = share.namespace();
            let _ = share.info_byte();
            let _ = share.version();
            let _ = share.is_sequence_start();
            let _ = share.is_compact_share();
            let _ = share.sequence_len();
            let _ = share.is_padding();
            let _ = share.raw_data();
            let _ = share.signer();
            let _ = share.raw_data_using_reserved();
            prop_assert_eq!(&Share::from_bytes(*share.as_bytes()).unwrap(), share);
        }
        let _ = parse_blobs(&shares);
        let _ = parse_txs(&shares);
        let _ = get_share_range_for_namespace(&shares, TX_NAMESPACE);

        let raw = vec![7u8; len];
        match Share::from_slice(&raw) {
            Ok(share) => {
                prop_assert_eq!(len, SHARE_SIZE);
                prop_assert_eq!(share.as_bytes().as_slice(), raw.as_slice());
            }
            Err(err) => {
                prop_assert_ne!(len, SHARE_SIZE);
                prop_assert_eq!(err, Error::InvalidShareLength { actual: len, expected: SHARE_SIZE });
            }
        }
    }
}

// Go parity of `parse_blobs` (go-square `ParseBlobs`).
proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// A fibre blob (share version 2) splits into one share and parses back
    /// to the same blob, alone and between other blobs.
    #[test]
    fn fibre_blobs_round_trip_through_shares(
        namespace in user_namespace(),
        fibre_version in any::<u32>(),
        commitment in any::<[u8; 32]>(),
        signer in any::<[u8; 20]>(),
        before in proptest::option::of(blob()),
        after in proptest::option::of(blob()),
    ) {
        let fibre = Blob::new_v2(namespace, fibre_version, &commitment, signer).unwrap();
        let shares = fibre.to_shares().unwrap();
        prop_assert_eq!(shares.len(), 1);
        let content = decode_blob_shares(&fibre, &shares)?;
        prop_assert_eq!(content[..4].to_vec(), fibre_version.to_be_bytes().to_vec());
        prop_assert_eq!(&content[4..36], commitment.as_slice());
        prop_assert!(content[36..].iter().all(|b| *b == 0));
        prop_assert_eq!(parse_blobs(&shares), Ok(vec![fibre.clone()]));

        let blobs: Vec<Blob> = before.into_iter().chain([fibre]).chain(after).collect();
        prop_assert_eq!(parse_blobs(&split_blobs(&blobs).unwrap()), Ok(blobs));
    }

    /// A fibre share whose sequence length is not the 36 bytes of a fibre
    /// blob is not a blob.
    #[test]
    fn fibre_share_with_another_length_is_rejected(
        namespace in user_namespace(),
        commitment in any::<[u8; 32]>(),
        signer in any::<[u8; 20]>(),
        len in prop_oneof![1u32..36, 37u32..400],
    ) {
        let fibre = Blob::new_v2(namespace, 0, &commitment, signer).unwrap();
        let mut raw = *fibre.to_shares().unwrap()[0].as_bytes();
        raw[SPARSE_HEADER..SPARSE_HEADER + SEQUENCE_LEN].copy_from_slice(&len.to_be_bytes());
        let share = Share::from_bytes(raw).unwrap();
        prop_assert_eq!(parse_blobs(&[share]), Err(Error::InvalidBlob));
    }

    /// A continuation share that has another namespace than the start of
    /// its sequence is rejected. The parser must not put the bytes of one
    /// namespace into the blob of another.
    #[test]
    fn continuation_share_of_another_namespace_is_rejected(
        data in (483usize..1500).prop_flat_map(bytes),
        other_data in (483usize..1500).prop_flat_map(bytes),
        signer in proptest::option::of(any::<[u8; 20]>()),
        at in any::<prop::sample::Index>(),
    ) {
        // Two user namespaces (one-byte IDs are reserved namespaces).
        let namespace = Namespace::new_v0(&[1, 0]).unwrap();
        let other_namespace = Namespace::new_v0(&[2, 0]).unwrap();
        let blob = match signer {
            Some(signer) => Blob::new_v1(namespace, data, signer).unwrap(),
            None => Blob::new_v0(namespace, data).unwrap(),
        };
        let other = Blob::new_v0(other_namespace, other_data).unwrap();
        let mut shares = blob.to_shares().unwrap();
        let other_shares = other.to_shares().unwrap();
        prop_assert_eq!(parse_blobs(&shares), Ok(vec![blob]));

        // Replace one continuation share by one of the other namespace.
        let at = 1 + at.index(shares.len() - 1);
        shares[at] = other_shares[1].clone();
        prop_assert_eq!(parse_blobs(&shares), Err(Error::InvalidSparseShare));
    }

    /// A namespace padding share exists for every valid namespace and
    /// supported share version, also for the namespaces of compact shares
    /// (transactions, pay-for-blob, pay-for-fibre): it is the namespace,
    /// the info byte of a sequence start, and zeros (go-square
    /// `NamespacePaddingShare`, which drops the padding that does not fit
    /// after the reserved bytes of a compact share).
    #[test]
    fn namespace_padding_share_is_a_start_share_of_zeros(
        namespace in prop_oneof![
            3 => user_namespace(),
            1 => Just(TX_NAMESPACE),
            1 => Just(PAY_FOR_BLOB_NAMESPACE),
            1 => Just(shares::PAY_FOR_FIBRE_NAMESPACE),
            1 => Just(PRIMARY_RESERVED_PADDING_NAMESPACE),
            1 => Just(TAIL_PADDING_NAMESPACE),
        ],
        share_version in 0u8..3,
        count in 0usize..4,
    ) {
        let share = namespace_padding_share(namespace, share_version).unwrap();
        let mut expected = namespace.into_bytes().to_vec();
        expected.push(share_version << 1 | 1);
        expected.resize(SHARE_SIZE, 0);
        prop_assert_eq!(share.as_bytes().to_vec(), expected);
        let many = namespace_padding_shares(namespace, share_version, count).unwrap();
        prop_assert_eq!(many, vec![share; count]);
    }
}
