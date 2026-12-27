//! `countExecutableMsgs` (celestia-app v10 `app/msg_count.go`): the weight
//! of a tx's messages against the per-block SDK message limit.

use celestia_proto::Any;
use celestia_proto::celestia::zkism::v1::{
    MsgCreateInterchainSecurityModule, MsgSubmitMessages, MsgUpdateInterchainSecurityModule,
};
use celestia_proto::celestia_core_proto::abci::BlockLimits;
use celestia_proto::cosmos::authz::v1beta1::MsgExec;
use celestia_proto::cosmos::gov::v1::MsgSubmitProposal;
use celestia_proto::hyperlane::core::v1::MsgProcessMessage;
use celestia_proto::ibc::applications::interchain_accounts::host::v1::MsgModuleQuerySafe;
use celestia_proto::ibc::core::channel::v1::{Channel, MsgRecvPacket, Packet};
use prost::{Message, Name};
use sdk::Context;

/// `appconsts.MaxSDKMessages` before v12.
pub const MAX_SDK_MESSAGES: usize = 600;

/// `appconsts.MaxSDKMessages` from v12.
const MAX_SDK_MESSAGES_V12: usize = 300;
/// `appconsts.MaxZKProofMessages` (v12).
pub(crate) const MAX_ZK_PROOF_MESSAGES: usize = 64;
/// `appconsts.MaxISMSignatures` (v12).
pub(crate) const MAX_ISM_SIGNATURES: usize = 2048;

/// zkism's `MsgUpdateVerifyingKeys` (new in v12; no bindings here yet).
const UPDATE_VERIFYING_KEYS_TYPE_URL: &str = "/celestia.zkism.v1.MsgUpdateVerifyingKeys";

// ante requires the gas limit to cover what hyperlane then charges.
const _: () = assert!(
    x_ante::celestia::GAS_PER_ISM_SIGNATURE_RECOVERY
        == x_hyperlane::ism::GAS_PER_SIGNATURE_RECOVERY
);

const _: () = assert!(
    x_ante::celestia::MULTISIG_ISM_VALIDATORS_MAX == x_hyperlane::ism::MULTISIG_VALIDATORS_MAX
);

/// The most SDK messages that a block, and so a tx, of `version` can hold.
pub(crate) const fn max_sdk_messages(version: u64) -> usize {
    if sdk::version::is_v12(version) {
        MAX_SDK_MESSAGES_V12
    } else {
        MAX_SDK_MESSAGES
    }
}

/// `blockLimits`: the per-block limits the mempool applies when it reaps
/// (`None` before v12, whose Go releases do not report them).
pub(crate) fn block_limits(version: u64) -> Option<BlockLimits> {
    sdk::version::is_v12(version).then_some(BlockLimits {
        max_sdk_gas: crate::proposal::MAX_SDK_GAS,
        max_sdk_messages: MAX_SDK_MESSAGES_V12 as u64,
        max_zk_proof_messages: MAX_ZK_PROOF_MESSAGES as u64,
        max_ism_signatures: MAX_ISM_SIGNATURES as u64,
    })
}

/// `blockMsgCounts`: what the txs of a block use of the per-block message
/// limits. `PayForFibre` and blob txs are not counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlockMsgCounts {
    sdk_messages: usize,
    zk_proof_messages: usize,
    ism_signatures: usize,
}

impl BlockMsgCounts {
    /// The counts with `msgs` added, or `None` if the block then exceeds a
    /// limit of `version`.
    pub(crate) fn add(
        self,
        version: u64,
        ctx: Option<&mut Context<'_>>,
        msgs: &[Any],
    ) -> Result<Option<Self>, NoStore> {
        let mut next = self;
        // First, as in Go: this count stops once past its limit, while the
        // others walk every entry of an ICA payload.
        next.sdk_messages += count_executable_msgs(ctx, msgs)?;
        if next.sdk_messages > max_sdk_messages(version) {
            return Ok(None);
        }
        if !sdk::version::is_v12(version) {
            return Ok(Some(next));
        }
        next.zk_proof_messages += count_zk_proof_msgs(msgs);
        if next.zk_proof_messages > MAX_ZK_PROOF_MESSAGES {
            return Ok(None);
        }
        next.ism_signatures += count_ism_signatures(msgs);
        if next.ism_signatures > MAX_ISM_SIGNATURES {
            return Ok(None);
        }
        Ok(Some(next))
    }
}

/// Applies celestia-app v11's local admission policy. v10.6.0 predates
/// the limit, and v12 moved it into the ante chain.
pub(crate) fn validate_local_module_query_requests(version: u64, msgs: &[Any]) -> sdk::Result<()> {
    if version == 11 {
        x_ante::celestia::validate_module_query_requests(msgs)?;
    }
    Ok(())
}

/// `icatypes.HostPortID`.
const ICA_HOST_PORT: &str = "icahost";

/// Counting needed state that a zeroed Go context does not have (Go
/// panics; see [`count_executable_msgs`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoStore;

/// `countExecutableMsgs` over `msgs` as `GetMsgs` returns them
/// ([`sdk::tx::Tx::gogo_msgs`]). `ctx` is `None` when Go's context is
/// `sdk.Context{}` (an ante decorator returned it): reading the channel
/// then panics, reported as [`NoStore`]. From v12 the count reads no channel state.
pub fn count_executable_msgs(
    mut ctx: Option<&mut Context<'_>>,
    msgs: &[Any],
) -> Result<usize, NoStore> {
    if sdk::version::is_v12(sdk::version::app_version()) {
        return Ok(count_sdk_message_gas_weight(msgs));
    }
    sum_msg_weights(msgs, MAX_SDK_MESSAGES, |packet| {
        count_ica_packet_msgs(ctx.as_deref_mut(), packet)
    })
}

/// The ante gas count must stay the same when an ICA channel changes
/// encoding between proposal and execution. Count under both encodings.
pub(crate) fn count_sdk_message_gas_weight(msgs: &[Any]) -> usize {
    use std::convert::Infallible;
    match sum_msg_weights(msgs, MAX_SDK_MESSAGES_V12, |packet| {
        Ok::<_, Infallible>(ica_payload(packet).map_or(0, |data| {
            txdecode::count_cosmos_tx_entries(&data)
                .max(count_json_msgs_v12(&data))
                .unwrap_or(MAX_SDK_MESSAGES_V12)
        }))
    }) {
        Ok(weight) => weight,
    }
}

fn sum_msg_weights<E>(
    msgs: &[Any],
    limit: usize,
    mut ica_count: impl FnMut(&Packet) -> Result<usize, E>,
) -> Result<usize, E> {
    let mut count = 0;
    for msg in msgs {
        count += msg_weight(msg, &mut ica_count)?;
        if count > limit {
            return Ok(count);
        }
    }
    Ok(count)
}

fn msg_weight<E>(
    msg: &Any,
    ica_count: &mut impl FnMut(&Packet) -> Result<usize, E>,
) -> Result<usize, E> {
    if msg.type_url == MsgExec::type_url() {
        let Ok(exec) = MsgExec::decode(msg.value.as_slice()) else {
            return Ok(1);
        };
        // GetMessages succeeds for every tx that decoded (the decoder
        // unpacked each inner Any). The tx keeps inner messages as
        // received: count their gogoproto decodings, as Go does.
        let mut n = 1;
        for m in &exec.msgs {
            let m = txdecode::prost_compatible(m).unwrap_or_else(|| m.clone());
            n += leaf_weight(&m, ica_count)?;
        }
        return Ok(n);
    }
    leaf_weight(msg, ica_count)
}

fn leaf_weight<E>(
    msg: &Any,
    ica_count: &mut impl FnMut(&Packet) -> Result<usize, E>,
) -> Result<usize, E> {
    if msg.type_url == MsgModuleQuerySafe::type_url() {
        return Ok(
            MsgModuleQuerySafe::decode(msg.value.as_slice()).map_or(1, |m| 1 + m.requests.len())
        );
    }
    if msg.type_url == MsgRecvPacket::type_url() {
        let packet = MsgRecvPacket::decode(msg.value.as_slice())
            .ok()
            .and_then(|m| m.packet)
            .unwrap_or_default();
        return Ok(1 + ica_count(&packet)?);
    }
    Ok(1)
}

/// `countZKProofMsgs`: the messages that verify a ZK proof or parse a
/// verifying key, also inside authz and ICA wrappers.
pub(crate) fn count_zk_proof_msgs(msgs: &[Any]) -> usize {
    let weigh_type_url = |url: &str| usize::from(is_zk_proof_type_url(url));
    sum_weights(msgs, MAX_ZK_PROOF_MESSAGES, &|msg| {
        if msg.type_url == MsgRecvPacket::type_url() {
            return ica_packet_weight(msg, weigh_type_url, MAX_ZK_PROOF_MESSAGES + 1);
        }
        weigh_type_url(&msg.type_url)
    })
}

/// `countISMSignatures`: the signatures that Hyperlane `MsgProcessMessage`
/// metadata carries, also inside authz wrappers. An ICA payload shows type
/// URLs but not metadata lengths, so a `MsgProcessMessage` there counts as
/// over the limit.
pub(crate) fn count_ism_signatures(msgs: &[Any]) -> usize {
    let over = MAX_ISM_SIGNATURES + 1;
    sum_weights(msgs, MAX_ISM_SIGNATURES, &|msg| {
        if msg.type_url == MsgRecvPacket::type_url() {
            let weigh = |url: &str| {
                if url == MsgProcessMessage::type_url() {
                    over
                } else {
                    0
                }
            };
            return ica_packet_weight(msg, weigh, over);
        }
        if msg.type_url != MsgProcessMessage::type_url() {
            return 0;
        }
        MsgProcessMessage::decode(msg.value.as_slice()).map_or(0, |m| {
            x_ante::celestia::process_message_signatures(&m.metadata)
        })
    })
}

fn is_zk_proof_type_url(url: &str) -> bool {
    url == MsgCreateInterchainSecurityModule::type_url()
        || url == MsgUpdateInterchainSecurityModule::type_url()
        || url == MsgSubmitMessages::type_url()
        || url == UPDATE_VERIFYING_KEYS_TYPE_URL
}

/// `isFanOutTypeURL`: messages that dispatch further messages, which the
/// ICA payload walk cannot see into.
fn is_fan_out_type_url(url: &str) -> bool {
    url == MsgExec::type_url()
        || url == MsgSubmitProposal::type_url()
        || url == MsgRecvPacket::type_url()
}

/// Sums `weigh` over `msgs` and the messages of each `MsgExec` (`execWeight`:
/// one level, since ante rejects a nested `MsgExec`). Stops past `limit`.
fn sum_weights(msgs: &[Any], limit: usize, weigh: &impl Fn(&Any) -> usize) -> usize {
    let mut count = 0;
    for msg in msgs {
        count += if msg.type_url == MsgExec::type_url() {
            exec_weight(msg, weigh)
        } else {
            weigh(msg)
        };
        if count > limit {
            break;
        }
    }
    count
}

fn exec_weight(exec: &Any, weigh: &impl Fn(&Any) -> usize) -> usize {
    let Ok(exec) = MsgExec::decode(exec.value.as_slice()) else {
        return 0;
    };
    exec.msgs
        .iter()
        .filter(|msg| msg.type_url != MsgExec::type_url())
        .map(|msg| weigh(&txdecode::prost_compatible(msg).unwrap_or_else(|| msg.clone())))
        .sum()
}

/// `countICAPacketWeighted`: sums `weigh` over the type URLs that the ICA
/// host could dispatch under either encoding, or `over` if the payload
/// decodes under neither.
fn ica_packet_weight(msg: &Any, weigh: impl Fn(&str) -> usize, over: usize) -> usize {
    let packet = MsgRecvPacket::decode(msg.value.as_slice())
        .ok()
        .and_then(|m| m.packet)
        .unwrap_or_default();
    let Some(data) = ica_payload(&packet) else {
        return 0;
    };
    let sum = |urls: Vec<String>| {
        if urls.iter().any(|url| is_fan_out_type_url(url)) {
            return over;
        }
        urls.iter().map(|url| weigh(url)).sum()
    };
    proto_msg_type_urls(&data)
        .map(sum)
        .max(json_msg_type_urls(&data).map(sum))
        .unwrap_or(over)
}

/// The type URLs of a proto3 `CosmosTx`, or `None` if the host's decoder
/// rejects the bytes.
fn proto_msg_type_urls(data: &[u8]) -> Option<Vec<String>> {
    txdecode::wire_fields(data)?
        .into_iter()
        .filter(|(number, _)| *number == 1)
        .map(|(_, any)| any_type_url(any?))
        .collect()
}

/// `protoAnyTypeURL`: like the decoder, keeps the last type URL.
fn any_type_url(any: &[u8]) -> Option<String> {
    let mut type_url = String::new();
    for (number, payload) in txdecode::wire_fields(any)? {
        match number {
            1 => type_url = String::from_utf8_lossy(payload?).into_owned(),
            2 => {
                payload?;
            }
            _ => {}
        }
    }
    Some(type_url)
}

/// The type URLs of a proto3json `CosmosTx`, or `None` if the host's decoder
/// rejects the bytes. The last `@type` of an entry wins.
fn json_msg_type_urls(data: &[u8]) -> Option<Vec<String>> {
    use gojson::Kind;
    json_msgs_v12(data)?
        .iter()
        .map(|entry| {
            let Kind::Object(members) = &entry.kind else {
                return Some(String::new());
            };
            let last = members.iter().rfind(|(key, _)| {
                gostr::equal_fold(&gostr::from_go_bytes(key.as_bytes()), "@type")
            });
            match last.map(|(_, value)| &value.kind) {
                None | Some(Kind::Null) => Some(String::new()),
                Some(Kind::String(url)) => Some(url.clone()),
                Some(_) => None,
            }
        })
        .collect()
}

fn ica_payload(packet: &Packet) -> Option<Vec<u8>> {
    (packet.destination_port == ICA_HOST_PORT)
        .then(|| ica_packet_data(&packet.data))
        .flatten()
}

/// `data.UnmarshalJSON` (`InterchainAccountPacketData`, jsonpb) with
/// `type == EXECUTE_TX`; returns its `data`.
fn ica_packet_data(bz: &[u8]) -> Option<Vec<u8>> {
    let (ty, data) = x_icahost::host::packet_data(bz)?;
    (ty == 1).then_some(data)
}

/// ibc-go `host.ChannelIdentifierValidator`.
fn valid_channel_id(id: &str) -> bool {
    !id.trim().is_empty()
        && !id.contains('/')
        && (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-#[]<>".contains(&c))
}

/// `channelKeeper.GetAppVersion`.
fn app_version(ctx: &mut Context<'_>, port: &str, channel: &str) -> Option<String> {
    let key = format!("channelEnds/ports/{port}/channels/{channel}");
    let bz = ctx.multistore().get("ibc", key.as_bytes()).ok()??;
    Channel::decode(bz.as_slice()).ok().map(|c| c.version)
}

/// `icatypes.MetadataFromVersion` → `Encoding`.
fn metadata_encoding(version: &str) -> Option<String> {
    x_icahost::host::metadata_from_version(version)
        .ok()
        .map(|m| m.encoding)
}

/// `countICAPacketMsgs`.
fn count_ica_packet_msgs(ctx: Option<&mut Context<'_>>, packet: &Packet) -> Result<usize, NoStore> {
    let Some(data) = ica_payload(packet) else {
        return Ok(0);
    };
    if !valid_channel_id(&packet.destination_channel) {
        return Ok(MAX_SDK_MESSAGES);
    }
    let ctx = ctx.ok_or(NoStore)?;
    let Some(version) = app_version(ctx, &packet.destination_port, &packet.destination_channel)
    else {
        return Ok(MAX_SDK_MESSAGES);
    };
    let Some(encoding) = metadata_encoding(&version) else {
        return Ok(MAX_SDK_MESSAGES);
    };
    let count = match encoding.as_str() {
        "proto3" => count_proto_msgs(&data),
        "proto3json" => count_json_msgs(&data),
        _ => None,
    };
    Ok(count.unwrap_or(MAX_SDK_MESSAGES))
}

fn uvarint(b: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for (i, &byte) in b.iter().enumerate().take(10) {
        if i == 9 && byte > 1 {
            return None;
        }
        v |= u64::from(byte & 0x7f) << (7 * i);
        if byte < 0x80 {
            return Some((v, i + 1));
        }
    }
    None
}

/// `countProtoMsgs`: entries of field 1 (bytes) of a proto3 `CosmosTx`.
fn count_proto_msgs(mut bz: &[u8]) -> Option<usize> {
    let mut count = 0;
    while !bz.is_empty() {
        let (tag, n) = uvarint(bz)?;
        bz = &bz[n..];
        let num = tag >> 3;
        // protowire `ConsumeTag`: field numbers up to `math.MaxInt32`.
        if num == 0 || num > i32::MAX as u64 {
            return None;
        }
        let n = match tag & 7 {
            0 => uvarint(bz)?.1,
            1 => (bz.len() >= 8).then_some(8)?,
            2 => {
                let (len, n) = uvarint(bz)?;
                let end = n.checked_add(usize::try_from(len).ok()?)?;
                (end <= bz.len()).then_some(end)?
            }
            5 => (bz.len() >= 4).then_some(4)?,
            _ => return None,
        };
        if num == 1 && tag & 7 == 2 {
            count += 1;
        }
        bz = &bz[n..];
    }
    Some(count)
}

fn count_json_msgs_v12(data: &[u8]) -> Option<usize> {
    json_msgs_v12(data).map(|msgs| msgs.len())
}

/// v12 reads the first JSON object as a stream of exact "messages" keys.
/// Go decodes only the last value into the message array.
fn json_msgs_v12(data: &[u8]) -> Option<Vec<gojson::Value>> {
    fn trim(raw: &[u8]) -> &[u8] {
        let n = raw
            .iter()
            .take_while(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
            .count();
        &raw[n..]
    }

    let mut rest = trim(data);
    if rest.starts_with(b"null") {
        return Some(Vec::new());
    }
    rest = trim(rest.strip_prefix(b"{")?);
    if rest.starts_with(b"}") {
        return Some(Vec::new());
    }
    loop {
        let key = gojson::first_value(rest).ok()?.span;
        let raw = &rest[key.clone()];
        if raw.first() != Some(&b'"') || gojson::unquote(raw) != "messages" {
            return None;
        }
        rest = trim(&rest[key.end..]).strip_prefix(b":")?;
        let value = gojson::first_value(rest).ok()?.span;
        let raw = &rest[value.clone()];
        rest = trim(&rest[value.end..]);
        if rest.starts_with(b"}") {
            use gojson::Kind;
            return match &mut gojson::parse(raw).ok()?.kind {
                Kind::Null => Some(Vec::new()),
                Kind::Array(items)
                    if items
                        .iter()
                        .all(|v| matches!(v.kind, Kind::Null | Kind::Object(_))) =>
                {
                    Some(std::mem::take(items))
                }
                _ => None,
            };
        }
        rest = trim(rest.strip_prefix(b",")?);
    }
}

/// `countJSONMsgs`: `encoding/json` `Unmarshal` into
/// `struct{ Messages []struct{} }`. Go validates the whole input first
/// (`checkValid`: at most 10 000 nested levels, also inside values the
/// decoder skips), reads invalid UTF-8 inside a string as U+FFFD, matches
/// each object key to the field exactly or by `EqualFold` (`foldName`), lets
/// the last matching key win (`null` empties the slice), and fails the
/// whole call on any type mismatch even when a later key overwrites it.
#[must_use]
pub fn count_json_msgs(bz: &[u8]) -> Option<usize> {
    use gojson::Kind;
    let v = gojson::parse(bz).ok()?;
    let members = match &v.kind {
        Kind::Null => return Some(0),
        Kind::Object(m) => m,
        _ => return None,
    };
    let (mut count, mut ok) = (0, true);
    for (k, val) in members {
        if k != "messages" && !gostr::equal_fold(&gostr::from_go_bytes(k.as_bytes()), "messages") {
            continue;
        }
        match &val.kind {
            Kind::Null => count = 0,
            // Each element is a `struct{}`: an object (members skipped) or
            // `null`; anything else is a type error.
            Kind::Array(items) => {
                ok &= items
                    .iter()
                    .all(|e| matches!(e.kind, Kind::Object(_) | Kind::Null));
                count = items.len();
            }
            _ => ok = false,
        }
    }
    ok.then_some(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use celestia_proto::cosmos::bank::v1beta1::MsgSend;

    /// A `MsgRecvPacket` of an ICA `EXECUTE_TX` packet with a protobuf key
    /// past `u32::MAX` (nightly fuzz-exec, deliver `ibc-edge` seed 3020):
    /// prost rejects the bytes as received, gogoproto decodes them, so Go
    /// reads the packet (and its channel) where a prost decode counted one
    /// message.
    const RECV_PACKET_WIDE_KEY_TX: &[&str] = &[
        "0a99080a96080a222f6962632e636f72652e6368616e6e656c2e76312e4d7367526563765061636b657412ef07f8ffff",
        "ff3f010aa1010808123d696361636f6e74726f6c6c65722d63656c6573746961317a376e677a646a3336303670787371",
        "76376a33646c70707963346533687967337279386d6c361a0a6368616e6e656c2d37372207696361686f73742a096368",
        "616e6e656c2d3232327b2264617461223a222f77453d222c226d656d6f223a22222c2274797065223a22545950455f45",
        "5845435554455f5458227d3a004080bca38fe6f290ed18128a060a88040a85040a6f636f6d6d69746d656e74732f706f",
        "7274732f696361636f6e74726f6c6c65722d63656c6573746961317a376e677a646a333630367078737176376a33646c",
        "70707963346533687967337279386d6c362f6368616e6e656c732f6368616e6e656c2d37372f73657175656e6365732f",
        "38122038e09095f2376dcbac78cfdd112f40db01bf8e7949cf6615b8c2b0ca4addb5fb1a0c0801180120012a040002a0",
        "02222a080112260204a0022054a67aa3a16a1991d0a5301aa94d0bb422fd3cb3d7adeb4e07c5d07a6cf16c2a20222a08",
        "0112260406a00220bb3f0b2ab016eb6fa39e62192c8abd7005701389a42a5fbc13dda615cbe14cae20222a0801122606",
        "0aa00220308490bde3d79e0e893bc9069f53914e9acdc8fdfc0cd13d08c03dfcd65cd84520222a080112260812a00220",
        "1e77bc660823b156f1aedf6f81aab220162f4ca11c2f5a9894e2367824f57d4d20222c080112050a2ca002201a2120f7",
        "60cf361192df1195ac6c740cf8a2000a3e38444053d80ad26a22211884cc77222a080112260e66a00220654e381bfeb3",
        "503b0054624236813d406d7c4739ab394a3a08cdf6b6d80fda2820222b0801122710e601a00220b7bcd94bcb85d0f74d",
        "5af3827de873efd6938fb41d05de07b992f29d84dafc7520222b0801122712f202a00220a3ae103512d85b18875a086c",
        "d9f8f06396a5820ab7f467868eb4fdbe2b236561200afc010af9010a03696263122050bbb9f26ece7af5bf2aa2ebbc1c",
        "4ebdb7760e5f1697904185665c00e864ca6b1a090801180120012a0100222708011201011a2003d82aa517051847a4bf",
        "891c7d326e4e0d22a3e4c3e7d14bc142a2731b58604f22250801122101c79a386cfbf13f5f09038bd1e798c16eec9b67",
        "8ba1d6a9807050519fc240c21622250801122101824b8fe40d0c9b2b3ebc3cee296aac01f7cbeb3bbd840e38c255e300",
        "663eee5c22250801122101031f969cb5c7a5afd3f041faef0ceb3fc7455df48a1d7dc2b7dfe2321ca8ff4d2227080112",
        "01011a201d39e1ea0f6c663ad7b33609b10bfb1fcd8704f6323396de95d198ce1958db9e1a050801109101222f63656c",
        "65737469613136726b35377567337a366a30726d30337a7a657775686d76346430753863376b33663775773012680a50",
        "0a460a1f2f636f736d6f732e63727970746f2e736563703235366b312e5075624b657912230a2103b94287437114b67c",
        "19738dae5c10de81dbdcd28c155c4037223c8049a4d0211b12040a020801180512140a0d0a0475746961120538303030",
        "31108092f4011a40ebafa50a0a8c6b2bb48c97be983abf318ba12615a42ab05886b7295ca63a12474f79174c2c0aa166",
        "6134c2e744a6945855a87761e11522644ffdc23a8803ad80",
    ];

    #[test]
    fn counts_the_gogoproto_decoding() {
        let raw = hex::decode(RECV_PACKET_WIDE_KEY_TX.concat()).unwrap();
        let tx = txdecode::decode(&raw).unwrap();
        assert_eq!(count_executable_msgs(None, tx.msgs()), Ok(1));
        assert_eq!(count_executable_msgs(None, tx.gogo_msgs()), Err(NoStore));
    }

    #[test]
    fn v12_counts_authz_and_ica_fanout_without_channel_state() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use celestia_proto::ibc::applications::interchain_accounts::v1::CosmosTx;
        let ica = |payload: &[u8]| {
            Any::pack(&MsgRecvPacket {
                packet: Some(Packet {
                    destination_port: ICA_HOST_PORT.into(),
                    destination_channel: "channel-123".into(),
                    data: format!(
                        r#"{{"type":"TYPE_EXECUTE_TX","data":"{}"}}"#,
                        STANDARD.encode(payload)
                    )
                    .into_bytes(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        let send = Any::pack(&MsgSend::default());
        let proto = CosmosTx {
            messages: vec![send.clone(); 2],
        }
        .encode_to_vec();
        let json_send = serde_json::json!({"@type": MsgSend::type_url()});
        let json = serde_json::json!({"messages": [json_send, json_send]}).to_string();
        for payload in [proto.as_slice(), json.as_bytes()] {
            let msgs = [ica(payload)];
            sdk::version::set_app_version(11);
            assert_eq!(count_executable_msgs(None, &msgs), Err(NoStore));
            sdk::version::set_app_version(12);
            assert_eq!(count_executable_msgs(None, &msgs), Ok(3));
            assert_eq!(count_sdk_message_gas_weight(&msgs), 3);
            let exec = Any::pack(&MsgExec {
                msgs: vec![send.clone(), ica(payload)],
                ..Default::default()
            });
            assert_eq!(count_sdk_message_gas_weight(&[exec]), 5);
        }
        assert_eq!(count_sdk_message_gas_weight(&[ica(&[0xff])]), 1 + 300);
        sdk::version::set_app_version(0);
    }

    fn ica_packet(payload: &[u8]) -> Any {
        use base64::{Engine, engine::general_purpose::STANDARD};
        Any::pack(&MsgRecvPacket {
            packet: Some(Packet {
                destination_port: ICA_HOST_PORT.into(),
                data: format!(
                    r#"{{"type":"TYPE_EXECUTE_TX","data":"{}"}}"#,
                    STANDARD.encode(payload)
                )
                .into_bytes(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn exec(msgs: Vec<Any>) -> Any {
        Any::pack(&MsgExec {
            msgs,
            ..Default::default()
        })
    }

    fn cosmos_tx(messages: Vec<Any>) -> Vec<u8> {
        celestia_proto::ibc::applications::interchain_accounts::v1::CosmosTx { messages }
            .encode_to_vec()
    }

    /// Hyperlane metadata of `len` bytes, in hex.
    fn process_message(prefix: &str, len: usize) -> Any {
        Any::pack(&MsgProcessMessage {
            metadata: format!("{prefix}{}", "00".repeat(len)),
            ..Default::default()
        })
    }

    /// The per-block limits of v12, each at its limit and one past it. v11
    /// has only the higher SDK message limit.
    #[test]
    fn block_message_limits_follow_the_version() {
        let full = |version, msgs: &[Any]| {
            sdk::version::set_app_version(version);
            let counts = BlockMsgCounts::default()
                .add(version, None, msgs)
                .unwrap()
                .expect("the block is within its limits");
            let more = counts.add(version, None, &msgs[..1]).unwrap();
            sdk::version::set_app_version(0);
            more.is_none()
        };
        let send = Any::pack(&MsgSend::default());
        assert!(full(11, &vec![send.clone(); 600]));
        assert!(!full(11, &vec![send.clone(); 599]));
        assert!(full(12, &vec![send.clone(); 300]));
        assert!(!full(12, &vec![send; 299]));

        let submit = Any::pack(&MsgSubmitMessages::default());
        assert!(full(12, &vec![submit.clone(); 64]));
        assert!(!full(12, &vec![submit.clone(); 63]));
        assert!(!full(11, &vec![submit; 64]));

        let process = process_message("", 68 + 512 * 65);
        assert!(full(12, &vec![process.clone(); 4]));
        assert!(!full(12, &vec![process.clone(); 3]));
        assert!(!full(11, &vec![process; 4]));
    }

    /// The counts match celestia-app v12 `countZKProofMsgs` on the same
    /// messages, including ICA payloads that the host cannot decode.
    #[test]
    fn zk_proof_messages_are_counted_through_authz_and_ica() {
        let submit = Any::pack(&MsgSubmitMessages::default());
        let send = Any::pack(&MsgSend::default());
        let all = [
            Any::pack(&MsgCreateInterchainSecurityModule::default()),
            Any::pack(&MsgUpdateInterchainSecurityModule::default()),
            submit.clone(),
            Any {
                type_url: UPDATE_VERIFYING_KEYS_TYPE_URL.into(),
                value: Vec::new(),
            },
        ];
        assert_eq!(count_zk_proof_msgs(&all), 4);
        assert_eq!(count_zk_proof_msgs(std::slice::from_ref(&send)), 0);
        // One level of MsgExec; a nested MsgExec is rejected by the ante.
        let nested = exec(vec![
            submit.clone(),
            exec(vec![submit.clone()]),
            send.clone(),
        ]);
        assert_eq!(count_zk_proof_msgs(&[nested]), 1);

        let over = MAX_ZK_PROOF_MESSAGES + 1;
        let json = |entries: &str| ica_packet(format!(r#"{{"messages":[{entries}]}}"#).as_bytes());
        let url = MsgSubmitMessages::type_url();
        let cases = [
            (
                ica_packet(&cosmos_tx(vec![submit.clone(), send.clone()])),
                1,
            ),
            (exec(vec![ica_packet(&cosmos_tx(vec![submit.clone()]))]), 1),
            (json(&format!(r#"{{"@type":"{url}"}},null,{{}}"#)), 1),
            // encoding/json: the last duplicate key wins, also over another type.
            (json(&format!(r#"{{"@type":1,"@type":"{url}"}}"#)), 1),
            (json(&format!(r#"{{"@type":"{url}","@type":null}}"#)), 0),
            // The host cannot decode these, or they dispatch further messages.
            (json(r#"{"@type":1}"#), over),
            (ica_packet(&[0xff]), over),
            (ica_packet(&cosmos_tx(vec![exec(vec![])])), over),
            (
                json(&format!(r#"{{"@type":"{}"}}"#, MsgExec::type_url())),
                over,
            ),
        ];
        for (i, (msg, want)) in cases.into_iter().enumerate() {
            assert_eq!(count_zk_proof_msgs(&[msg]), want, "case {i}");
        }
        // Counting stops at the first message past the limit.
        assert_eq!(count_zk_proof_msgs(&vec![submit; 100]), over);
    }

    /// The counts match celestia-app v12 `countISMSignatures` on the same
    /// messages.
    #[test]
    fn ism_signatures_follow_the_multisig_metadata_layouts() {
        for (prefix, len, want) in [
            ("", 68, 0),
            ("", 68 + 65, 1),
            ("0x", 68 + 3 * 65, 3),
            ("", 1096 + 2 * 65, 2),
            ("", 68 + 64, 0),
            ("", 10, 0),
            // An odd number of hex digits.
            ("0", 68 + 65, 0),
        ] {
            let msg = process_message(prefix, len);
            assert_eq!(count_ism_signatures(&[msg]), want, "{prefix:?} {len}");
        }
        let two = process_message("", 68 + 2 * 65);
        assert_eq!(
            count_ism_signatures(&[two.clone(), exec(vec![two.clone()])]),
            4
        );
        // An ICA payload is counted by type URL only, so it is over the limit.
        assert_eq!(
            count_ism_signatures(&[ica_packet(&cosmos_tx(vec![two]))]),
            MAX_ISM_SIGNATURES + 1
        );
        let send = Any::pack(&MsgSend::default());
        assert_eq!(
            count_ism_signatures(&[ica_packet(&cosmos_tx(vec![send]))]),
            0
        );
    }

    #[test]
    fn v12_json_counts_the_last_exact_messages_key_of_the_first_value() {
        assert_eq!(
            count_json_msgs_v12(br#"{"messages":null,"messages":[{}]} {}"#),
            Some(1)
        );
        assert_eq!(count_json_msgs_v12(br#"{"Messages":[{}]}"#), None);
        assert_eq!(count_json_msgs_v12(br#"{"messages":[],"memo":""}"#), None);
        assert_eq!(count_json_msgs_v12(br#"{"messages":[{}],}"#), None);
        assert_eq!(count_json_msgs_v12(b"null"), Some(0));
    }

    #[test]
    fn proto_and_json_counts() {
        assert_eq!(count_proto_msgs(&[0x0a, 0x00, 0x0a, 0x01, 0x05]), Some(2));
        assert_eq!(count_proto_msgs(&[0x0b]), None);
        // protowire `ConsumeTag`: field numbers up to 2^31 - 1 (2^29 is fine).
        assert_eq!(
            count_proto_msgs(&[0x0a, 0x00, 0x80, 0x80, 0x80, 0x80, 0x10, 0x00]),
            Some(1)
        );
        assert_eq!(
            count_proto_msgs(&[0x0a, 0x00, 0xf8, 0xff, 0xff, 0xff, 0x3f, 0x00]),
            Some(1)
        );
        assert_eq!(
            count_proto_msgs(&[0x0a, 0x00, 0x80, 0x80, 0x80, 0x80, 0x40, 0x00]),
            None
        );
        assert_eq!(count_json_msgs(br#"{"messages":[{},{}]}"#), Some(2));
        assert_eq!(count_json_msgs(br#"{"Messages":[{}]}"#), Some(1));
        assert_eq!(count_json_msgs(b"[1]"), None);
        assert_eq!(count_json_msgs(b"null"), Some(0));
        assert_eq!(count_json_msgs(b"{\"messages\":[1]}"), None);
        assert_eq!(count_json_msgs(b"{\"messages\":[{},null]} x"), None);
        // encoding/json: invalid UTF-8 in a string is U+FFFD; keys match
        // by EqualFold (long s); the last matching key wins; a type error
        // fails the call even when a later key overwrites the field; a
        // lone surrogate escape is no error.
        assert_eq!(
            count_json_msgs(b"{\"messages\":[{\"memo\":\"m\xffo\"}]}"),
            Some(1)
        );
        assert_eq!(
            count_json_msgs("{\"me\u{17f}\u{17f}ages\":[{}]}".as_bytes()),
            Some(1)
        );
        assert_eq!(
            count_json_msgs(br#"{"messages":[{}],"MESSAGES":[{},{}]}"#),
            Some(2)
        );
        assert_eq!(
            count_json_msgs(br#"{"messages":[{}],"Messages":null}"#),
            Some(0)
        );
        assert_eq!(
            count_json_msgs(br#"{"messages":"x","messages":[{}]}"#),
            None
        );
        assert_eq!(
            count_json_msgs(br#"{"\ud800":1,"messages":[{}],"x":"\udc00"}"#),
            Some(1)
        );
        assert_eq!(count_json_msgs(br#"{"messages":[{"a":1e400}]}"#), Some(1));
        // `checkValid`'s 10 000-level limit, also inside skipped values
        // (Go v10.4.0 oracle, `json_count`).
        let deep = |d: usize| format!("{}0{}", "[".repeat(d), "]".repeat(d));
        let at = |d: usize| format!(r#"{{"messages":[{{}}],"x":{}}}"#, deep(d - 1));
        assert_eq!(count_json_msgs(at(129).as_bytes()), Some(1));
        assert_eq!(count_json_msgs(at(10_000).as_bytes()), Some(1));
        assert_eq!(count_json_msgs(at(10_001).as_bytes()), None);
        let inner = format!(r#"{{"messages":[{{"a":{}}}]}}"#, deep(9_998));
        assert_eq!(count_json_msgs(inner.as_bytes()), None);
        assert_eq!(
            ica_packet_data(b"{\"type\":\"TYPE_EXECUTE_TX\",\"data\":\"AQI=\",\"memo\":\"\xff\"}"),
            Some(vec![1, 2])
        );
        assert!(valid_channel_id("channel-0"));
        assert!(!valid_channel_id("chan"));
        assert_eq!(
            ica_packet_data(br#"{"type":"TYPE_EXECUTE_TX","data":"AQI="}"#),
            Some(vec![1, 2])
        );
    }
}
