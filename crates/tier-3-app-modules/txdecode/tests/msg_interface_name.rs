//! `sdk.Msg` is an alias of gogoproto's anonymous `proto.Message` interface,
//! so Go's `UnpackAny` error names it with `%T` as an interface literal.

#![allow(
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use celestia_proto::Any;
use celestia_proto::cosmos::authz::v1beta1::MsgExec;
use celestia_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
use prost::{Message, Name as _};

/// `celestia-appd tx decode` of this transaction, celestia-app v10.6.0 and
/// v11.0.0 alike.
const GO_LOG: &str = "no concrete type registered for type URL /cosmos.auth.v1beta1.BaseAccount \
     against interface *interface { ProtoMessage(); Reset(); String() string }: tx parse error";

#[test]
fn non_msg_type_url_in_msg_exec_names_the_go_interface_literal() {
    let exec = MsgExec {
        grantee: "celestia1fnkqcndst4mcynj7psupn6l60flrawltny3q7q".into(),
        msgs: vec![Any {
            type_url: celestia_proto::cosmos::auth::v1beta1::BaseAccount::type_url(),
            value: Vec::new(),
        }],
    };
    let raw = TxRaw {
        body_bytes: TxBody {
            messages: vec![Any::pack(&exec)],
            ..Default::default()
        }
        .encode_to_vec(),
        ..Default::default()
    }
    .encode_to_vec();
    for version in [10, 11] {
        let e = txdecode::decode_for(version, &raw).unwrap_err();
        assert_eq!((e.codespace, e.code), ("sdk", 2));
        assert_eq!(e.log, GO_LOG);
    }
}
