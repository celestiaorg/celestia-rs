//! Leopard Reed-Solomon: encode, erase, reconstruct. Block parts and
//! extended squares from peers are rebuilt through this codec.
//!
//! Input: `[data_shards, parity_shards, size, seed, erasure mask (32
//! bytes), shard bytes...]`. The shard counts are used as given, so shapes
//! that the encoder rejects also reach `reconstruct`.
//!
//! Checked beyond "does not panic":
//! - every SIMD kernel encodes to the same bytes as the scalar kernel;
//! - after erasing shards (at least `data_shards` remain), every kernel
//!   reconstructs the original bytes.
#![no_main]

use leopard::Kernel;
use libfuzzer_sys::fuzz_target;

const HEADER: usize = 4 + 32;

fn erased(mask: &[u8], i: usize) -> bool {
    mask[i / 8 % mask.len()] >> (i % 8) & 1 == 1
}

fuzz_target!(|data: &[u8]| {
    if data.len() < HEADER {
        return;
    }
    let data_shards = usize::from(data[0]);
    let parity_shards = usize::from(data[1]);
    // Mostly valid sizes (64..=256), sometimes not a multiple of 64.
    let shard_size = if data[2] & 0x80 == 0 {
        64 * (1 + usize::from(data[2] & 3))
    } else {
        usize::from(data[2] & 0x7f)
    };
    let fill = data[3];
    let mask = &data[4..HEADER];
    let body = &data[HEADER..];
    let total = data_shards + parity_shards;

    let mut original: Vec<Vec<u8>> = (0..total)
        .map(|i| {
            (0..shard_size)
                .map(|j| {
                    #[allow(clippy::cast_possible_truncation)]
                    let pad = fill.wrapping_add((i * 31 + j) as u8);
                    body.get(i * shard_size + j).copied().unwrap_or(pad)
                })
                .collect()
        })
        .collect();

    let encoded = leopard::encode_with(Kernel::Scalar, &mut original, data_shards).is_ok();
    if encoded {
        for k in Kernel::supported() {
            let mut other = original.clone();
            for shard in &mut other[data_shards..] {
                shard.fill(0xa5);
            }
            leopard::encode_with(k, &mut other, data_shards).expect("scalar encoded this shape");
            assert_eq!(other, original, "{k:?} parity differs from scalar");
        }
    }

    // Erase shards chosen by the mask, but keep `data_shards` of them when
    // the shape encoded (the roundtrip below needs a solvable system).
    let mut kept = total;
    let mut damaged = original.clone();
    for (i, shard) in damaged.iter_mut().enumerate() {
        if erased(mask, i) && (!encoded || kept > data_shards) {
            shard.clear();
            kept -= 1;
        }
    }
    for k in Kernel::supported() {
        let mut shards = damaged.clone();
        let result = leopard::reconstruct_with(k, &mut shards, data_shards);
        if encoded {
            result.expect("enough shards of a valid codeword remain");
            assert_eq!(shards, original, "{k:?} reconstructed other bytes");
        }
    }
});
