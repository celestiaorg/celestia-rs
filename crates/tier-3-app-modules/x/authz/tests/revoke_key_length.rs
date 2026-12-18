//! `MsgRevoke` with a `msg_type_url` that makes the grant key longer than
//! the store's key limit. cosmos-sdk store v1.1.3-celestia.3 panics in
//! `cachekv.Store.Get` (`AssertValidKey`, `MaxKeyLength = (1 << 17) - 1`)
//! after `gaskv` charged `ReadCostFlat`; the tx runner recovers the panic.
#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::similar_names,
    reason = "test code: unwraps fail the test and granter / grantee are the Go names"
)]

use celestia_proto::cosmos::authz::v1beta1::MsgRevoke;
use sdk::{Context, ExecMode, Header, Kind, MultiStore};

const MAX_KEY_LENGTH: usize = (1 << 17) - 1;
/// Grant key bytes around the URL: prefix, two length-prefixed addresses.
const KEY_OVERHEAD: usize = 43;

fn bech32(a: &[u8]) -> String {
    sdk::address::to_bech32(sdk::address::ACC_PREFIX, a)
}

/// Runs `handle_revoke` as the tx runner does (inside a recover scope) and
/// returns the error, the gas it used and the grant key length.
fn revoke(url_len: usize) -> (sdk::SdkError, u64, usize) {
    let mut m = MultiStore::new();
    for s in [x_authz::STORE_KEY, x_auth::STORE_KEY, x_bank::STORE_KEY] {
        m.mount(s, Kind::Iavl).unwrap();
    }
    let mut ctx = Context::new(&mut m, Header::default(), ExecMode::Finalize);
    let (granter, grantee) = ([1u8; 20], [2u8; 20]);
    let msg = MsgRevoke {
        granter: bech32(&granter),
        grantee: bech32(&grantee),
        msg_type_url: "a".repeat(url_len),
    };
    let key_len = x_authz::grant_key(&grantee, &granter, &msg.msg_type_url).len();
    let before = ctx.gas.consumed();
    let err =
        sdk::error::recover(|| x_authz::handle_revoke(&mut ctx, &msg).map(|_| ())).unwrap_err();
    (err, ctx.gas.consumed() - before, key_len)
}

#[test]
fn revoke_with_a_key_at_the_limit_is_not_found() {
    let (e, gas, key_len) = revoke(MAX_KEY_LENGTH - KEY_OVERHEAD);
    assert_eq!(key_len, MAX_KEY_LENGTH);
    assert_eq!((e.codespace, e.code), ("authz", 2));
    // ReadCostFlat + ReadCostPerByte * len(key)
    assert_eq!(gas, 1000 + 3 * MAX_KEY_LENGTH as u64);
}

#[test]
fn revoke_with_a_key_over_the_limit_is_the_store_panic() {
    let (e, gas, key_len) = revoke(MAX_KEY_LENGTH - KEY_OVERHEAD + 1);
    assert_eq!(key_len, MAX_KEY_LENGTH + 1);
    assert_eq!((e.codespace, e.code), ("undefined", 111_222));
    assert!(e.is_panic());
    assert_eq!(e.log, "key is too large");
    // Only ReadCostFlat: the panic comes before the per-byte charges.
    assert_eq!(gas, 1000);
}
