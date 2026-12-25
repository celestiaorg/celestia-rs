//! `set_prefixes` applies to the whole process, so it has its own test
//! binary with one test.

use sdk::address::{self, Prefixes};

// The first set wins, a different one is refused, and the address helpers
// accept the new prefixes and reject Celestia's.
#[test]
fn another_chain_sets_its_prefixes_once() {
    let hub = Prefixes {
        acc: "cosmos",
        valoper: "cosmosvaloper",
        valcons: "cosmosvalcons",
    };
    assert_eq!(address::set_prefixes(hub), Ok(()));
    assert_eq!(address::set_prefixes(hub), Ok(()));
    assert_eq!(address::set_prefixes(Prefixes::CELESTIA), Err(hub));
    assert_eq!(*address::prefixes(), hub);

    let bytes = [7; 20];
    let account = address::to_bech32("cosmos", &bytes);
    assert_eq!(address::acc_from_bech32(&account), Ok(bytes.to_vec()));
    assert_eq!(address::acc_codec_to_bytes(&account), Ok(bytes.to_vec()));
    let celestia = address::to_bech32("celestia", &bytes);
    let error = address::acc_from_bech32_go(&celestia);
    assert_eq!(
        error,
        Err("invalid Bech32 prefix; expected cosmos, got celestia".into())
    );
    let operator = address::to_bech32("cosmosvaloper", &bytes);
    assert_eq!(address::val_from_bech32(&operator), Ok(bytes.to_vec()));
}
