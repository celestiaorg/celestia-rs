//! Property tests for the data square layout (the `v4` builder that the
//! node uses) and for blob share commitments.
//!
//! A built square is decoded here from the layout rules alone and compared
//! with the transactions and blobs that went in. Commitments are compared
//! with a namespaced Merkle tree written in this file.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use proptest::prelude::*;
use shares::{
    Blob, CompactShareSplitter, IndexWrapper, NAMESPACE_SIZE, Namespace, PARITY_SHARES_NAMESPACE,
    PAY_FOR_BLOB_NAMESPACE, PAY_FOR_FIBRE_NAMESPACE, PRIMARY_RESERVED_PADDING_NAMESPACE, Share,
    TAIL_PADDING_NAMESPACE, TX_NAMESPACE, marshal_delimited_tx, parse_blobs, parse_txs,
};
use square::commitment::commitment_subtree_roots;
use square::v4::{
    self, BlobTx, Builder, ClassifiedTx, CompactShareCounter, FibreTx, sparse_shares_needed,
};
use square::{
    Error, blob_min_square_size, blob_shares_used_non_interactive_defaults, create_commitment,
    merkle_mountain_range_sizes, next_share_index, round_down_power_of_two,
    round_up_by_multiple_of, round_up_power_of_two, round_up_power_of_two_strict, sub_tree_width,
};

// --- Generators -------------------------------------------------------------

/// A user namespace from a small set, so that blobs share namespaces and
/// the stable sort by namespace matters.
fn user_namespace() -> impl Strategy<Value = Namespace> {
    (1u8..5, 0u8..2).prop_map(|(a, b)| Namespace::new_v0(&[a, b]).expect("valid namespace"))
}

fn bytes(len: impl Strategy<Value = usize>) -> impl Strategy<Value = Vec<u8>> {
    len.prop_flat_map(|len| proptest::collection::vec(any::<u8>(), len))
}

/// A blob data length: short, or near a share boundary, up to a few shares.
fn blob_len(first: usize) -> impl Strategy<Value = usize> {
    prop_oneof![
        2 => 1usize..60,
        3 => (0usize..6, 0usize..5).prop_map(move |(shares, delta)| {
            (first + shares * 482 + delta).saturating_sub(2).max(1)
        }),
        1 => 1usize..6000,
    ]
}

fn blob() -> impl Strategy<Value = Blob> {
    prop_oneof![
        (user_namespace(), bytes(blob_len(478)))
            .prop_map(|(ns, data)| Blob::new_v0(ns, data).expect("valid v0 blob")),
        (user_namespace(), bytes(blob_len(458)), any::<[u8; 20]>())
            .prop_map(|(ns, data, signer)| Blob::new_v1(ns, data, signer).expect("valid v1 blob")),
    ]
}

fn normal_tx() -> impl Strategy<Value = Vec<u8>> {
    bytes(prop_oneof![1usize..300, 440usize..520, 900usize..1000])
}

fn blob_tx() -> impl Strategy<Value = BlobTx> {
    (bytes(1usize..200), proptest::collection::vec(blob(), 1..4))
        .prop_map(|(tx, blobs)| BlobTx { tx, blobs })
}

fn fibre_tx() -> impl Strategy<Value = FibreTx> {
    (
        bytes(1usize..200),
        user_namespace(),
        any::<u32>(),
        any::<[u8; 32]>(),
        any::<[u8; 20]>(),
    )
        .prop_map(|(tx, ns, version, commitment, signer)| FibreTx {
            tx,
            system_blob: Blob::new_v2(ns, version, &commitment, signer).expect("valid v2 blob"),
        })
}

/// The transactions of a block, in the order the builder requires: normal
/// transactions, then blob transactions, then pay-for-fibre transactions.
#[derive(Debug, Clone)]
struct Block {
    normal: Vec<Vec<u8>>,
    blob: Vec<BlobTx>,
    fibre: Vec<FibreTx>,
    threshold: usize,
}

impl Block {
    fn classified(&self) -> Vec<ClassifiedTx> {
        self.normal
            .iter()
            .cloned()
            .map(ClassifiedTx::Normal)
            .chain(self.blob.iter().cloned().map(ClassifiedTx::Blob))
            .chain(self.fibre.iter().cloned().map(ClassifiedTx::Fibre))
            .collect()
    }

    /// All blobs in the order the builder receives them.
    fn blobs(&self) -> Vec<Blob> {
        self.blob
            .iter()
            .flat_map(|tx| tx.blobs.iter().cloned())
            .chain(self.fibre.iter().map(|tx| tx.system_blob.clone()))
            .collect()
    }
}

fn block() -> impl Strategy<Value = Block> {
    (
        proptest::collection::vec(normal_tx(), 0..5),
        proptest::collection::vec(blob_tx(), 0..4),
        proptest::collection::vec(fibre_tx(), 0..3),
        prop_oneof![Just(1usize), Just(2usize), Just(4usize), Just(64usize)],
    )
        .prop_map(|(normal, blob, fibre, threshold)| Block {
            normal,
            blob,
            fibre,
            threshold,
        })
}

// --- Reference: namespaced Merkle tree over 29-byte namespaces --------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct NmtNode {
    min: Vec<u8>,
    max: Vec<u8>,
    digest: [u8; 32],
}

impl NmtNode {
    fn leaf(namespace: &[u8], data: &[u8]) -> Self {
        let mut preimage = vec![0u8];
        preimage.extend_from_slice(namespace);
        preimage.extend_from_slice(data);
        Self {
            min: namespace.to_vec(),
            max: namespace.to_vec(),
            digest: hash::sha256(&preimage),
        }
    }

    fn parent(left: &Self, right: &Self) -> Self {
        let mut preimage = vec![1u8];
        preimage.extend(left.to_bytes());
        preimage.extend(right.to_bytes());
        // The parity namespace on the right is ignored.
        let max = if right.min == PARITY_SHARES_NAMESPACE.as_bytes() {
            left.max.clone()
        } else {
            right.max.clone()
        };
        Self {
            min: left.min.clone(),
            max,
            digest: hash::sha256(&preimage),
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        [self.min.as_slice(), self.max.as_slice(), &self.digest].concat()
    }
}

/// The root over original-data shares, built bottom-up with a stack of
/// perfect subtrees. Each leaf is the share's namespace, then the share.
fn nmt_root(shares: &[Share]) -> NmtNode {
    let mut stack: Vec<(NmtNode, usize)> = Vec::new();
    for share in shares {
        let raw = share.as_bytes();
        stack.push((NmtNode::leaf(&raw[..NAMESPACE_SIZE], raw), 1));
        while stack.len() >= 2 && stack[stack.len() - 1].1 == stack[stack.len() - 2].1 {
            let (right, size) = stack.pop().expect("right");
            let (left, _) = stack.pop().expect("left");
            stack.push((NmtNode::parent(&left, &right), size * 2));
        }
    }
    let (mut root, _) = stack.pop().expect("at least one share");
    while let Some((left, _)) = stack.pop() {
        root = NmtNode::parent(&left, &root);
    }
    root
}

fn merkle_root(items: &[Vec<u8>]) -> [u8; 32] {
    merkle::root_from_byte_slices(items)
}

// --- Helpers ----------------------------------------------------------------

fn namespace_of(share: &Share) -> Namespace {
    share.namespace().expect("share namespace")
}

/// The index after the last share of `namespace`, starting at `from`.
fn end_of_run(shares: &[Share], from: usize, namespace: Namespace) -> usize {
    from + shares[from..]
        .iter()
        .take_while(|share| namespace_of(share) == namespace)
        .count()
}

/// The data bytes of compact shares `[start, end)` of one namespace, where
/// `first` is the index of that namespace's first share.
fn compact_content(shares: &[Share], first: usize, start: usize, end: usize) -> Vec<u8> {
    let mut content = Vec::new();
    for (i, share) in shares.iter().enumerate().take(end).skip(start) {
        // Namespace, info byte, reserved bytes; the first share also has
        // the sequence length.
        let header = NAMESPACE_SIZE + 1 + 4 + if i == first { 4 } else { 0 };
        content.extend_from_slice(&share.as_bytes()[header..]);
    }
    content
}

/// The number of compact shares for a stream of `len` bytes: 474 bytes in
/// the first share and 478 in each other share.
fn compact_shares(len: usize) -> usize {
    match len {
        0 => 0,
        1..=474 => 1,
        _ => 1 + (len - 474).div_ceil(478),
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The square of a block has the specified layout: a power-of-two
    /// width; transactions, wrapped pay-for-blobs, pay-for-fibre
    /// transactions, reserved padding, blobs and tail padding in that
    /// order with namespaces that never decrease; every transaction and
    /// every blob recoverable from its shares; blobs sorted by namespace
    /// (ties in arrival order); each blob at an index that is a multiple
    /// of its subtree width; and only namespace padding between blobs.
    #[test]
    fn square_has_the_specified_layout(block in block()) {
        let mut builder = Builder::new(64, block.threshold).unwrap();
        for tx in &block.normal {
            prop_assert!(builder.append_tx(tx));
        }
        for tx in &block.blob {
            prop_assert_eq!(builder.append_blob_tx(tx), Ok(true));
        }
        for tx in &block.fibre {
            prop_assert_eq!(builder.append_fibre_tx(tx), Ok(true));
        }
        let worst_case = builder.current_size();
        let square = builder.export().unwrap();
        // The one-call constructors give the same square.
        let classified = block.classified();
        prop_assert_eq!(&v4::construct(&classified, 64, block.threshold).unwrap(), &square);
        prop_assert_eq!(&v4::construct_rc4(&classified, 64, block.threshold).unwrap(), &square);

        let shares = square.as_shares();
        let width = square.size();
        prop_assert!(width.is_power_of_two());
        prop_assert_eq!(shares.len(), width * width);
        if classified.is_empty() {
            prop_assert!(square.is_empty_square());
            prop_assert_eq!((worst_case, width), (0, 1));
            return Ok(());
        }
        // The width is the smallest that holds the worst-case share count.
        prop_assert!(worst_case <= width * width);
        prop_assert!(width == 1 || worst_case > (width / 2) * (width / 2));

        for pair in shares.windows(2) {
            prop_assert!(namespace_of(&pair[0]) <= namespace_of(&pair[1]));
        }

        // The compact regions.
        let tx_end = end_of_run(shares, 0, TX_NAMESPACE);
        let pfb_end = end_of_run(shares, tx_end, PAY_FOR_BLOB_NAMESPACE);
        let pff_end = end_of_run(shares, pfb_end, PAY_FOR_FIBRE_NAMESPACE);
        let blobs_start = end_of_run(shares, pff_end, PRIMARY_RESERVED_PADDING_NAMESPACE);
        prop_assert_eq!(&parse_txs(&shares[..tx_end]).unwrap(), &block.normal);
        let fibre_txs: Vec<Vec<u8>> = block.fibre.iter().map(|tx| tx.tx.clone()).collect();
        prop_assert_eq!(&parse_txs(&shares[pfb_end..pff_end]).unwrap(), &fibre_txs);
        let wrapped = parse_txs(&shares[tx_end..pfb_end]).unwrap();
        prop_assert_eq!(&square.wrapped_pfbs().unwrap(), &wrapped);
        prop_assert_eq!(wrapped.len(), block.blob.len());

        // The tail padding, and the blob area before it.
        let tail_start = shares
            .iter()
            .position(|share| namespace_of(share) == TAIL_PADDING_NAMESPACE)
            .unwrap_or(shares.len());
        for share in &shares[tail_start..] {
            prop_assert_eq!(share, &shares::tail_padding_shares(1)[0]);
        }
        for share in &shares[pff_end..blobs_start] {
            prop_assert_eq!(share, &shares::reserved_padding_shares(1)[0]);
        }

        // Each wrapped pay-for-blob points at its blobs.
        let mut placed: Vec<(usize, usize, Blob)> = Vec::new();
        for (wrapper, blob_tx) in wrapped.iter().zip(&block.blob) {
            let wrapper = IndexWrapper::decode(wrapper).unwrap().expect("an index wrapper");
            prop_assert_eq!(&wrapper.tx, &blob_tx.tx);
            prop_assert_eq!(wrapper.share_indexes.len(), blob_tx.blobs.len());
            for (index, blob) in wrapper.share_indexes.iter().zip(&blob_tx.blobs) {
                let start = *index as usize;
                let count = blob.to_shares().unwrap().len();
                prop_assert_eq!(count, sparse_shares_needed(blob.data_len(), blob.has_signer()));
                prop_assert!(start >= blobs_start && start + count <= tail_start);
                prop_assert_eq!(&parse_blobs(&shares[start..start + count]).unwrap(), core::slice::from_ref(blob));
                placed.push((start, count, blob.clone()));
            }
        }

        // All blobs, fibre system blobs too, are in the blob area in
        // namespace order, and nothing else is.
        let mut expected = block.blobs();
        expected.sort_by_key(Blob::namespace);
        let found = parse_blobs(&shares[blobs_start..tail_start]).unwrap();
        prop_assert_eq!(&found, &expected);
        if expected.is_empty() {
            prop_assert_eq!(blobs_start, pff_end, "reserved padding without blobs");
            prop_assert_eq!(tail_start, blobs_start);
        }

        // Walk the blob area: each blob starts at a multiple of its subtree
        // width, after the smallest possible namespace padding.
        let mut cursor = blobs_start;
        let mut previous: Option<&Blob> = None;
        for blob in &expected {
            let count = sparse_shares_needed(blob.data_len(), blob.has_signer());
            let subtree_width = sub_tree_width(count, block.threshold).unwrap();
            let start = cursor.next_multiple_of(subtree_width);
            for share in &shares[cursor..start] {
                let previous = previous.expect("padding only after a blob");
                let padding = shares::namespace_padding_share(previous.namespace(), previous.share_version());
                prop_assert_eq!(share, &padding.unwrap());
            }
            prop_assert_eq!(&parse_blobs(&shares[start..start + count]).unwrap(), core::slice::from_ref(blob));
            if blob.share_version() != 2 {
                prop_assert!(placed.iter().any(|(s, c, b)| (*s, *c) == (start, count) && b == blob));
            }
            cursor = start + count;
            previous = Some(blob);
        }
        prop_assert_eq!(cursor, tail_start);
    }

    /// The share range the builder reports for a transaction holds the
    /// bytes of that transaction in the exported square.
    #[test]
    fn tx_share_range_holds_the_transaction(block in block()) {
        let mut builder = Builder::new(64, block.threshold).unwrap();
        for tx in block.classified() {
            let added = match &tx {
                ClassifiedTx::Normal(tx) => builder.append_tx(tx),
                ClassifiedTx::Blob(tx) => builder.append_blob_tx(tx).unwrap(),
                ClassifiedTx::Fibre(tx) => builder.append_fibre_tx(tx).unwrap(),
            };
            prop_assert!(added);
        }
        let square = builder.export().unwrap();
        let shares = square.as_shares();
        let tx_end = end_of_run(shares, 0, TX_NAMESPACE);
        let pfb_end = end_of_run(shares, tx_end, PAY_FOR_BLOB_NAMESPACE);
        let wrapped = square.wrapped_pfbs().unwrap();

        let units = block
            .normal
            .iter()
            .map(|tx| (tx.clone(), 0))
            .chain(wrapped.iter().map(|tx| (tx.clone(), tx_end)))
            .chain(block.fibre.iter().map(|tx| (tx.tx.clone(), pfb_end)));
        let mut count = 0;
        for (index, (unit, first)) in units.enumerate() {
            let (start, end) = builder.find_tx_share_range(index).unwrap();
            prop_assert!(start < end && end <= shares.len(), "range {start}..{end}");
            prop_assert!(start >= first);
            let content = compact_content(shares, first, start, end);
            prop_assert!(
                contains(&content, &marshal_delimited_tx(&unit)),
                "tx {index} is not in shares {start}..{end}"
            );
            // The range is tight: the transaction is in no smaller range.
            if end - start > 1 {
                let without_first = compact_content(shares, first, start + 1, end);
                let without_last = compact_content(shares, first, start, end - 1);
                prop_assert!(!contains(&without_first, &marshal_delimited_tx(&unit)));
                prop_assert!(!contains(&without_last, &marshal_delimited_tx(&unit)));
            }
            count = index + 1;
        }
        prop_assert!(builder.find_tx_share_range(count).is_err());
    }

    /// The subtree roots of a blob's commitment are nodes of the row trees
    /// of the square it is in: each one covers an aligned range of shares
    /// inside one row, and is the namespaced Merkle root of those shares.
    /// The commitment is the Merkle root of the subtree roots.
    #[test]
    fn commitment_subtree_roots_are_row_tree_nodes(block in block()) {
        let square = v4::construct(&block.classified(), 64, block.threshold).unwrap();
        let shares = square.as_shares();
        let width = square.size();
        let wrapped = square.wrapped_pfbs().unwrap();
        for (wrapper, blob_tx) in wrapped.iter().zip(&block.blob) {
            let wrapper = IndexWrapper::decode(wrapper).unwrap().expect("an index wrapper");
            for (index, blob) in wrapper.share_indexes.iter().zip(&blob_tx.blobs) {
                let count = blob.to_shares().unwrap().len();
                let subtree_width = sub_tree_width(count, block.threshold).unwrap();
                prop_assert!(subtree_width <= width);
                let sizes = merkle_mountain_range_sizes(count as u64, subtree_width as u64).unwrap();
                let roots = commitment_subtree_roots(blob, block.threshold).unwrap();
                prop_assert_eq!(roots.len(), sizes.len());

                let mut cursor = *index as usize;
                for (size, root) in sizes.iter().zip(&roots) {
                    let size = usize::try_from(*size).unwrap();
                    prop_assert!(size.is_power_of_two());
                    prop_assert_eq!(cursor % size, 0, "subtree at {} of size {}", cursor, size);
                    prop_assert_eq!(cursor / width, (cursor + size - 1) / width, "subtree spans rows");
                    prop_assert_eq!(root, &nmt_root(&shares[cursor..cursor + size]).to_bytes());
                    cursor += size;
                }
                prop_assert_eq!(cursor, *index as usize + count);
                prop_assert_eq!(
                    create_commitment(blob, merkle_root, block.threshold),
                    Ok(merkle::root_from_byte_slices(&roots))
                );
            }
        }
    }

    /// A commitment depends on the namespace, the data, the share version
    /// and the signer of a blob, and on nothing else: it is the Merkle root
    /// of the namespaced roots of the blob's own shares, cut into a Merkle
    /// mountain range of subtrees no wider than the subtree width.
    #[test]
    fn commitment_matches_reference(
        blob in blob(),
        threshold in prop_oneof![Just(1usize), Just(2usize), Just(3usize), Just(64usize)],
    ) {
        let shares = blob.to_shares().unwrap();
        let subtree_width = sub_tree_width(shares.len(), threshold).unwrap();
        let mut roots = Vec::new();
        let mut rest = shares.as_slice();
        while !rest.is_empty() {
            // The largest power of two that fits, capped by the width.
            let mut size = 1;
            while size * 2 <= rest.len() && size * 2 <= subtree_width {
                size *= 2;
            }
            let (tree, tail) = rest.split_at(size);
            roots.push(nmt_root(tree).to_bytes());
            rest = tail;
        }
        prop_assert_eq!(&commitment_subtree_roots(&blob, threshold).unwrap(), &roots);
        let commitment = create_commitment(&blob, merkle_root, threshold).unwrap();
        prop_assert_eq!(commitment, merkle::root_from_byte_slices(&roots));

        // Any change to the blob changes the commitment.
        let mut data = blob.data.clone();
        data[0] ^= 1;
        let changed = Blob::new_with_signer(blob.namespace, data, blob.share_version, blob.signer).unwrap();
        prop_assert_ne!(create_commitment(&changed, merkle_root, threshold).unwrap(), commitment);
        let other_namespace = Namespace::new_v0(&[9, 9]).unwrap();
        let moved = Blob::new_with_signer(other_namespace, blob.data.clone(), blob.share_version, blob.signer).unwrap();
        prop_assert_ne!(create_commitment(&moved, merkle_root, threshold).unwrap(), commitment);
    }

    /// The share counter the builder uses to size the square agrees with
    /// the real compact share splitter after every transaction, and
    /// `revert` undoes the last `add`.
    #[test]
    fn compact_share_counter_matches_splitter(
        lens in proptest::collection::vec(
            prop_oneof![
                3 => 1usize..300,
                // Around the content sizes of the first and of the other
                // compact shares (474 and 478 bytes), with a length prefix.
                3 => (0usize..4, 0usize..8).prop_map(|(shares, delta)| (468 + shares * 478 + delta).max(1)),
                1 => 1usize..3000,
            ],
            1..12,
        ),
        pfb in any::<bool>(),
    ) {
        let namespace = if pfb { PAY_FOR_BLOB_NAMESPACE } else { TX_NAMESPACE };
        let mut splitter = CompactShareSplitter::new(namespace, 0).unwrap();
        let mut counter = CompactShareCounter::default();
        for len in lens {
            let before = counter;
            let size_before = counter.size();
            let diff = counter.add(len);
            splitter.write_tx(&vec![0xab; len]).unwrap();
            prop_assert_eq!(counter.size(), splitter.count(), "after a transaction of {} bytes", len);
            prop_assert_eq!(diff, counter.size() - size_before);

            let mut reverted = counter;
            reverted.revert();
            prop_assert_eq!(reverted.size(), before.size());
            prop_assert_eq!(reverted.remainder(), before.remainder());
        }
        prop_assert_eq!(splitter.export().unwrap().len(), counter.size());
    }

    /// Reverting the last transaction of each kind gives the builder that
    /// never saw it: the same size and the same exported square.
    #[test]
    fn revert_gives_the_builder_without_the_transaction(
        block in block(),
        extra_tx in normal_tx(),
        extra_blob in blob_tx(),
        extra_fibre in fibre_tx(),
    ) {
        let fill = |builder: &mut Builder, upto: usize| {
            if upto >= 1 {
                for tx in &block.normal {
                    assert!(builder.append_tx(tx));
                }
            }
            if upto >= 2 {
                for tx in &block.blob {
                    assert!(builder.append_blob_tx(tx).unwrap());
                }
            }
            if upto >= 3 {
                for tx in &block.fibre {
                    assert!(builder.append_fibre_tx(tx).unwrap());
                }
            }
        };

        for kind in 1..=3 {
            let mut builder = Builder::new(64, block.threshold).unwrap();
            fill(&mut builder, kind);
            let mut plain = builder.clone();
            let size = builder.current_size();
            let revert = match kind {
                1 => {
                    prop_assert!(builder.append_tx(&extra_tx));
                    builder.revert_last_tx()
                }
                2 => {
                    prop_assert_eq!(builder.append_blob_tx(&extra_blob), Ok(true));
                    builder.revert_last_blob_tx()
                }
                _ => {
                    prop_assert_eq!(builder.append_fibre_tx(&extra_fibre), Ok(true));
                    builder.revert_last_pay_for_fibre_tx()
                }
            };
            prop_assert_eq!(revert, Ok(()));
            prop_assert_eq!(builder.current_size(), size);
            prop_assert_eq!(builder.export(), plain.export());
            // Only the last transaction can be reverted, and only once.
            let again = match kind {
                1 => builder.revert_last_tx(),
                2 => builder.revert_last_blob_tx(),
                _ => builder.revert_last_pay_for_fibre_tx(),
            };
            prop_assert!(again.is_err());
        }
    }

    /// A transaction that does not fit is refused and leaves the builder as
    /// it was. A block that does not fit in the maximum square is an error
    /// that names the first transaction that did not fit.
    #[test]
    fn full_square_refuses_transactions(block in block(), max_log in 0u32..3) {
        let max = 1usize << max_log;
        let mut builder = Builder::new(max, block.threshold).unwrap();
        let mut accepted = Vec::new();
        let mut first_refused = None;
        // The length of the stream of accepted normal transactions.
        let mut normal_bytes = 0;
        for (index, tx) in block.classified().into_iter().enumerate() {
            let before = builder.clone();
            let added = match &tx {
                ClassifiedTx::Normal(tx) => builder.append_tx(tx),
                ClassifiedTx::Blob(tx) => builder.append_blob_tx(tx).unwrap(),
                ClassifiedTx::Fibre(tx) => builder.append_fibre_tx(tx).unwrap(),
            };
            prop_assert!(builder.current_size() <= max * max);
            // A normal transaction is accepted exactly when the shares it
            // adds still fit; a square can be filled to its last share.
            if let ClassifiedTx::Normal(tx) = &tx {
                let shares_before = compact_shares(normal_bytes);
                normal_bytes += marshal_delimited_tx(tx).len();
                let fits = before.current_size() + compact_shares(normal_bytes) - shares_before
                    <= max * max;
                prop_assert_eq!(added, fits);
                if !added {
                    normal_bytes -= marshal_delimited_tx(tx).len();
                }
            }
            if added {
                accepted.push(tx);
            } else {
                prop_assert_eq!(builder.current_size(), before.current_size());
                prop_assert_eq!(builder.clone().export(), before.clone().export());
                first_refused.get_or_insert(index);
            }
        }
        let square = builder.export().unwrap();
        prop_assert!(square.size() <= max);
        // The square is the square of the accepted transactions alone.
        prop_assert_eq!(&v4::construct(&accepted, max, block.threshold).unwrap(), &square);
        let expected = first_refused.map_or(Ok(square), |index| {
            Err(Error::InvalidSquareSize { actual: index })
        });
        prop_assert_eq!(v4::construct(&block.classified(), max, block.threshold), expected);
    }

    /// The builder takes normal, then blob, then pay-for-fibre
    /// transactions. Any other order is rejected.
    #[test]
    fn transaction_order_is_enforced(block in block(), swap in any::<prop::sample::Index>()) {
        let classified = block.classified();
        prop_assert_eq!(v4::validate_tx_ordering(&classified), Ok(()));
        // Nothing to swap in a block of one transaction or none.
        if classified.len() < 2 {
            return Ok(());
        }
        let rank = |tx: &ClassifiedTx| match tx {
            ClassifiedTx::Normal(_) => 0,
            ClassifiedTx::Blob(_) => 1,
            ClassifiedTx::Fibre(_) => 2,
        };
        let mut shuffled = classified;
        let at = swap.index(shuffled.len() - 1);
        shuffled.swap(at, at + 1);
        let ordered = shuffled.windows(2).all(|pair| rank(&pair[0]) <= rank(&pair[1]));
        prop_assert_eq!(v4::validate_tx_ordering(&shuffled).is_ok(), ordered);
        prop_assert_eq!(v4::construct(&shuffled, 64, block.threshold).is_ok(), ordered);
    }

    /// The sizing helpers agree with plain arithmetic.
    #[test]
    fn sizing_helpers_match_arithmetic(
        n in prop_oneof![1usize..70, 1usize..100_000],
        cursor in 0usize..100_000,
        threshold in prop_oneof![Just(1usize), Just(2usize), Just(3usize), Just(64usize), 1usize..200],
    ) {
        let up = round_up_power_of_two(n);
        prop_assert!(up.is_power_of_two() && up >= n && up / 2 < n);
        let down = round_down_power_of_two(n).unwrap();
        prop_assert!(down.is_power_of_two() && down <= n && down * 2 > n);
        let strict = round_up_power_of_two_strict(n);
        prop_assert!(strict.is_power_of_two() && strict > n && strict / 2 <= n);
        prop_assert_eq!(round_down_power_of_two(0), Err(Error::InvalidSquareSize { actual: 0 }));

        // The smallest power-of-two width whose square holds `n` shares.
        let width = blob_min_square_size(n).unwrap();
        prop_assert!(width.is_power_of_two() && width * width >= n);
        prop_assert!(width == 1 || (width / 2) * (width / 2) < n);
        prop_assert_eq!(square::size(n), width);

        // The subtree width: the smallest power of two that needs at most
        // `threshold` subtrees for `n` shares, capped by the square width.
        let subtree_width = sub_tree_width(n, threshold).unwrap();
        let mut expected = 1;
        while expected * threshold < n {
            expected *= 2;
        }
        prop_assert_eq!(subtree_width, expected.min(width));
        prop_assert_eq!(sub_tree_width(0, threshold), Err(Error::InvalidSquareSize { actual: 0 }));
        prop_assert_eq!(sub_tree_width(n, 0), Err(Error::ZeroDivisor));

        let aligned = round_up_by_multiple_of(cursor, n).unwrap();
        prop_assert!(aligned >= cursor && aligned.is_multiple_of(n) && aligned - cursor < n);
        prop_assert_eq!(round_up_by_multiple_of(cursor, 0), Err(Error::ZeroDivisor));
        prop_assert_eq!(next_share_index(cursor, n, threshold), Ok(cursor.next_multiple_of(subtree_width)));
    }

    /// A Merkle mountain range cuts `total` leaves into the fewest
    /// power-of-two trees, largest first, none larger than the maximum.
    #[test]
    fn merkle_mountain_range_is_greedy(
        total in 0u64..5000,
        max_log in 0u32..8,
    ) {
        let max = 1u64 << max_log;
        let sizes = merkle_mountain_range_sizes(total, max).unwrap();
        prop_assert_eq!(sizes.iter().sum::<u64>(), total);
        let mut rest = total;
        for size in &sizes {
            prop_assert!(size.is_power_of_two() && *size <= max);
            // No larger allowed tree would fit.
            prop_assert!(*size == max || size * 2 > rest);
            rest -= size;
        }
        prop_assert!(sizes.windows(2).all(|pair| pair[0] >= pair[1]));
        prop_assert!(merkle_mountain_range_sizes(total, 0).is_err());
    }

    /// The non-interactive default placement puts each blob at the next
    /// multiple of its subtree width, and reports the shares used from the
    /// cursor to the end of the last blob.
    #[test]
    fn non_interactive_defaults_align_blobs(
        cursor in 0usize..500,
        lens in proptest::collection::vec(1usize..200, 0..6),
        threshold in prop_oneof![Just(1usize), Just(4usize), Just(64usize)],
    ) {
        let (used, indexes) = blob_shares_used_non_interactive_defaults(cursor, threshold, &lens).unwrap();
        prop_assert_eq!(indexes.len(), lens.len());
        let mut at = cursor;
        for (index, len) in indexes.iter().zip(&lens) {
            let subtree_width = sub_tree_width(*len, threshold).unwrap();
            let index = *index as usize;
            prop_assert!(index >= at && index - at < subtree_width && index.is_multiple_of(subtree_width));
            at = index + len;
        }
        prop_assert_eq!(used, at - cursor);
    }
}
