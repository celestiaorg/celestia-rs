//! The shared direct sign modes preserve the application's original bytes.

use celestia_proto::Any;
use celestia_proto::cosmos::tx::v1beta1::{AuthInfo, Fee, SignDoc, SignDocDirectAux, Tip};
use prost::Message as _;
use sdk::tx::Tx;
use sdk::version::SdkV046Scope;
use x_ante::signing::{SIGN_MODE_DIRECT, SIGN_MODE_DIRECT_AUX, SignerData, get_sign_bytes};

#[test]
#[expect(
    deprecated,
    reason = "test both generations of auxiliary signing with AuthInfo.tip"
)]
fn signing_uses_the_executing_sdk_and_preserves_go_strings() {
    // Compare against the generated protobufs. A present empty tip has
    // distinct wire bytes and only the original handler signs over it.
    let signer = SignerData {
        chain_id: gostr::from_go_bytes(b"chain-\xff").into_owned(),
        account_number: 128,
        sequence: 7,
        pub_key: Any {
            type_url: "/key".into(),
            value: vec![1, 2],
        },
        address: "signer".into(),
    };
    let tx = Tx {
        body_bytes: vec![0x12, 1, 0xfe],
        auth_info_bytes: vec![0x80, 0x01, 0x01],
        auth_info: AuthInfo {
            fee: Some(Fee {
                payer: "payer".into(),
                ..Fee::default()
            }),
            tip: Some(Tip::default()),
            ..AuthInfo::default()
        },
        ..Tx::default()
    };
    let sign = |mode| get_sign_bytes(mode, &signer, &tx).ok().and_then(Result::ok);
    let direct = SignDoc {
        body_bytes: tx.body_bytes.clone(),
        auth_info_bytes: tx.auth_info_bytes.clone(),
        chain_id: signer.chain_id.clone(),
        account_number: signer.account_number,
    };
    assert_eq!(sign(SIGN_MODE_DIRECT), Some(direct.encode_to_vec()));
    let mut auxiliary = SignDocDirectAux {
        body_bytes: tx.body_bytes.clone(),
        public_key: Some(signer.pub_key.clone()),
        chain_id: signer.chain_id.clone(),
        account_number: signer.account_number,
        sequence: signer.sequence,
        tip: None,
    };
    assert_eq!(sign(SIGN_MODE_DIRECT_AUX), Some(auxiliary.encode_to_vec()));
    let _legacy = SdkV046Scope::enter(3);
    auxiliary.tip.clone_from(&tx.auth_info.tip);
    assert_eq!(sign(SIGN_MODE_DIRECT_AUX), Some(auxiliary.encode_to_vec()));
    assert_eq!(sign(SIGN_MODE_DIRECT), Some(direct.encode_to_vec()));
}
