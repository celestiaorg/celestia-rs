//! Property tests of the code itself: the laws a systematic Reed-Solomon
//! code over GF(2^8) has, checked on every kernel without another
//! implementation. (`differential.rs` compares the bytes with
//! leopard-codec.)
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    missing_docs,
    reason = "test code: a failed unwrap is a test failure, and test helpers need no docs"
)]

use leopard::{Error, Kernel, ORDER};
use proptest::prelude::*;

/// The counts the encoder supports (leopard's FFT skew table limit).
fn supported(data: usize, parity: usize) -> bool {
    let m = parity.next_power_of_two();
    m >= data || data.is_multiple_of(m) || (data / m + 1) * m < 255
}

/// (data shards, parity shards): small shapes, the square's shapes
/// (k + k), and any supported shape.
fn counts() -> impl Strategy<Value = (usize, usize)> {
    prop_oneof![
        3 => (1usize..=12).prop_flat_map(|data| (Just(data), 1..=data)),
        2 => (0u32..=7).prop_map(|log| (1usize << log, 1usize << log)),
        3 => (1usize..ORDER - 1)
            .prop_flat_map(|data| (Just(data), 1..=(ORDER - data).min(data)))
            .prop_filter("supported counts", |(data, parity)| supported(*data, *parity)),
    ]
}

fn shards(count: usize, size: usize) -> impl Strategy<Value = Vec<Vec<u8>>> {
    proptest::collection::vec(proptest::collection::vec(any::<u8>(), size), count)
}

/// Counts, shard size and random data shards.
fn data_case() -> impl Strategy<Value = (usize, usize, usize, Vec<Vec<u8>>)> {
    (counts(), 1usize..=3).prop_flat_map(|((data, parity), blocks)| {
        let size = blocks * 64;
        (Just(data), Just(parity), Just(size), shards(data, size))
    })
}

/// The codeword of `data`: the data shards, then `parity` parity shards.
fn encode(kernel: Kernel, data: &[Vec<u8>], parity: usize, parity_fill: u8) -> Vec<Vec<u8>> {
    let size = data[0].len();
    let mut all = data.to_vec();
    all.resize(data.len() + parity, vec![parity_fill; size]);
    leopard::encode_with(kernel, &mut all, data.len()).unwrap();
    all
}

fn xor(a: &[Vec<u8>], b: &[Vec<u8>]) -> Vec<Vec<u8>> {
    a.iter()
        .zip(b)
        .map(|(x, y)| x.iter().zip(y).map(|(p, q)| p ^ q).collect())
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The code is systematic and a function of the data only: encoding
    /// keeps the data shards and gives the same parity whatever the parity
    /// shards held before.
    #[test]
    fn encoding_keeps_the_data_and_ignores_old_parity(
        (data, parity, _size, input) in data_case(),
        fill in any::<u8>(),
    ) {
        for kernel in Kernel::supported() {
            let zero_filled = encode(kernel, &input, parity, 0);
            prop_assert_eq!(zero_filled.len(), data + parity);
            prop_assert!(zero_filled[..data] == input[..], "{:?} changed a data shard", kernel);
            prop_assert!(zero_filled == encode(kernel, &input, parity, fill), "{:?} read old parity", kernel);
        }
    }

    /// The code is linear over XOR: the codeword of `a ^ b` is the XOR of
    /// the codewords of `a` and `b`, and the parity of zero data is zero.
    #[test]
    fn the_code_is_linear(
        (data, parity, size, a) in data_case(),
        seed in any::<u64>(),
    ) {
        // A second data set from `a`: rotated shards with a mixed-in seed.
        let b: Vec<Vec<u8>> = (0..data)
            .map(|i| {
                let seed_bytes = seed.rotate_left(u32::try_from(i % 64).unwrap()).to_le_bytes();
                a[(i + 1) % data].iter().enumerate().map(|(j, x)| x.rotate_left(3) ^ seed_bytes[j % 8]).collect()
            })
            .collect();
        for kernel in Kernel::supported() {
            let sum = encode(kernel, &xor(&a, &b), parity, 0);
            let expected = xor(&encode(kernel, &a, parity, 0), &encode(kernel, &b, parity, 0));
            prop_assert!(sum == expected, "{:?} is not linear for {}+{}", kernel, data, parity);
            let zero = encode(kernel, &vec![vec![0u8; size]; data], parity, 0xff);
            prop_assert!(zero.iter().all(|shard| shard.iter().all(|byte| *byte == 0)));
        }
    }

    /// The code works on each byte position alone, and every parity shard
    /// depends on every data shard (the minimum distance of the code is
    /// `parity + 1`): one changed data byte changes the byte at the same
    /// position of every parity shard, and no other byte.
    #[test]
    fn one_data_byte_changes_that_byte_of_every_parity_shard(
        (data, parity, size, input) in data_case(),
        shard in any::<prop::sample::Index>(),
        offset in any::<prop::sample::Index>(),
        change in 1u8..=255,
    ) {
        let (shard, offset) = (shard.index(data), offset.index(size));
        let mut changed_input = input.clone();
        changed_input[shard][offset] ^= change;
        for kernel in Kernel::supported() {
            let before = encode(kernel, &input, parity, 0);
            let after = encode(kernel, &changed_input, parity, 0);
            for (index, (x, y)) in before.iter().zip(&after).enumerate().skip(data) {
                for position in 0..size {
                    prop_assert_eq!(
                        x[position] != y[position],
                        position == offset,
                        "{:?}: parity shard {} byte {} after a change of data shard {} byte {}",
                        kernel, index - data, position, shard, offset
                    );
                }
            }
        }
    }

    /// The size of the shards does not change the code: the first 64-byte
    /// block of a codeword is the codeword of the first blocks.
    #[test]
    fn a_codeword_is_made_of_independent_blocks(
        (_data, parity, size, input) in data_case(),
        block in any::<prop::sample::Index>(),
    ) {
        let start = block.index(size / 64) * 64;
        let part: Vec<Vec<u8>> = input.iter().map(|shard| shard[start..start + 64].to_vec()).collect();
        for kernel in Kernel::supported() {
            let whole = encode(kernel, &input, parity, 0);
            let expected: Vec<Vec<u8>> = whole.iter().map(|shard| shard[start..start + 64].to_vec()).collect();
            prop_assert!(encode(kernel, &part, parity, 0) == expected, "{:?} block at {}", kernel, start);
        }
    }

    /// Any `data` shards of a codeword give back the whole codeword: with
    /// exactly `parity` shards erased (the most the code can repair),
    /// whichever they are, `reconstruct` restores every shard and does not
    /// touch the shards that were present. A complete codeword is left as
    /// it is, and one more erasure is `TooFewShards`.
    #[test]
    fn any_data_shards_of_a_codeword_reconstruct_it(
        (data, parity, _size, input) in data_case(),
        order in any::<u64>(),
        erasures in any::<prop::sample::Index>(),
    ) {
        let total = data + parity;
        // A permutation of the shard indexes from `order` (Fisher-Yates
        // with an xorshift stream).
        let mut indexes: Vec<usize> = (0..total).collect();
        let mut state = order | 1;
        for i in (1..total).rev() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            indexes.swap(i, usize::try_from(state % (i as u64 + 1)).unwrap());
        }
        // Mostly the maximum number of erasures, sometimes fewer.
        let erased = if erasures.index(4) == 0 { 1 + erasures.index(parity) } else { parity };
        for kernel in Kernel::supported() {
            let codeword = encode(kernel, &input, parity, 0);
            let mut complete = codeword.clone();
            leopard::reconstruct_with(kernel, &mut complete, data).unwrap();
            prop_assert!(complete == codeword);

            let mut damaged = codeword.clone();
            for index in &indexes[..erased] {
                damaged[*index].clear();
            }
            leopard::reconstruct_with(kernel, &mut damaged, data).unwrap();
            prop_assert!(damaged == codeword, "{:?}: {}+{} with {} erased", kernel, data, parity, erased);

            let mut too_many = codeword.clone();
            for index in &indexes[..=parity] {
                too_many[*index].clear();
            }
            prop_assert_eq!(
                leopard::reconstruct_with(kernel, &mut too_many, data),
                Err(Error::TooFewShards(data - 1, data))
            );
        }
    }

    /// `encode` and `reconstruct` accept exactly the shapes of the
    /// contract, for any shard count, data count and shard lengths, and
    /// they do not change an input they refuse. `encode` needs at most
    /// `ORDER` shards, between 1 and `data` parity shards in a supported
    /// combination, and shards of one length that is a positive multiple
    /// of 64. `reconstruct` also takes empty (missing) shards, as long as
    /// `data` shards are present.
    #[test]
    fn only_the_shapes_of_the_contract_are_accepted(
        lengths in prop_oneof![
            proptest::collection::vec(prop_oneof![Just(0usize), Just(64), Just(65), Just(128)], 0..10),
            (1usize..40).prop_map(|count| vec![64; count]),
            (0usize..12, prop_oneof![Just(32usize), Just(96), Just(2), Just(192)]).prop_map(|(count, len)| vec![len; count]),
            (0usize..300, prop_oneof![Just(0usize), Just(64), Just(63), Just(128)]).prop_map(|(count, len)| vec![len; count]),
            (1usize..200, 0usize..20, any::<u64>()).prop_map(|(count, holes, seed)| {
                let mut lengths = vec![64; count];
                for hole in 0..holes {
                    let at = seed.rotate_left(u32::try_from(hole * 7 % 64).unwrap()) % count as u64;
                    lengths[usize::try_from(at).unwrap()] = 0;
                }
                lengths
            }),
        ],
        // Any count up to the number of shards, a count next to the
        // half (where parity = data), or a count past the shards.
        data in prop_oneof![
            2 => any::<prop::sample::Index>().prop_map(|index| (Some(index), 0)),
            2 => (0usize..3).prop_map(|near| (None, near)),
            1 => (3usize..40).prop_map(|beyond| (None, beyond)),
        ],
    ) {
        let count = lengths.len();
        let data = match data {
            (Some(index), _) => index.index(count + 1),
            (None, near) if near < 3 => (count / 2 + near).saturating_sub(1),
            (None, beyond) => count + beyond,
        };
        let parity = count.saturating_sub(data);
        let size = lengths.iter().copied().find(|len| *len != 0).unwrap_or(0);
        let present = lengths.iter().filter(|len| **len != 0).count();
        let counts_fit = count <= ORDER && parity <= data;
        let encodable = counts_fit
            && parity >= 1
            && supported(data, parity)
            && size != 0
            && size % 64 == 0
            && present == count
            && lengths.iter().all(|len| *len == size);
        let reconstructible = counts_fit
            && (parity == 0 || supported(data, parity))
            && lengths.iter().all(|len| *len == size || *len == 0)
            && (present == count || (present >= data && size % 64 == 0));

        let input: Vec<Vec<u8>> = lengths
            .iter()
            .enumerate()
            .map(|(i, len)| vec![u8::try_from(i % 251).unwrap(); *len])
            .collect();
        for kernel in Kernel::supported() {
            let mut shards = input.clone();
            let result = leopard::encode_with(kernel, &mut shards, data);
            prop_assert_eq!(result.is_ok(), encodable, "encode {:?}: {:?}, {} data", result, lengths, data);
            if result.is_err() {
                prop_assert!(shards == input, "a refused input changed");
            }

            let mut shards = input.clone();
            let result = leopard::reconstruct_with(kernel, &mut shards, data);
            prop_assert_eq!(result.is_ok(), reconstructible, "reconstruct {:?}: {:?}, {} data", result, lengths, data);
            if result.is_err() {
                prop_assert!(shards == input, "a refused input changed");
            } else {
                prop_assert!(shards.iter().all(|shard| shard.len() == size));
            }
        }
    }
}
