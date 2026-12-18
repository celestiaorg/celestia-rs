//! Driver-built flows of the light-client catalogue
//! ([`crate::ibcclient::Flow`]): a connection with a delay period, the
//! packets of a dedicated transfer channel, and two ICS-27 host channels
//! (the ORDERED one is closed and opened again). Each step is one catalogue
//! case; a step whose earlier steps did not land is skipped with a reason.

use super::Height;
use super::{
    Any, CP_CLIENT, CP_CONNECTION, Driver, MerklePrefix, StepCtx, TRUSTING, attr, base64_std, ch,
    conn, packet_of, proof_height,
};
use crate::ibcclient::{DELAY_PERIOD, Flow, IcaChan, IcaPkt, PkBad, UpCancel, UpConfirm, UpTry};

/// The counterparty's end of the delayed connection.
const CP_DELAY_CONN: &str = "connection-901";
/// The counterparty's transfer channel over the delayed connection.
const CP_DELAY_CHAN: &str = "channel-901";
/// The counterparty's transfer channel of the packet flow.
const CP_PK_CHAN: &str = "channel-902";
/// The counterparty's ICS-27 controller ports and channels.
const ICA_JSON_PORT: &str = "icacontroller-flowjson";
const ICA_JSON_CHAN: &str = "channel-903";
const ICA_JSON_ACTIVE_CHAN: &str = "channel-904";
const ICA_JSON_REOPEN_CHAN: &str = "channel-905";
const ICA_PROTO_PORT: &str = "icacontroller-flowproto";
const ICA_PROTO_CHAN: &str = "channel-906";
/// Seconds after the time jump before the delayed packet is relayed again:
/// 40 blocks of 5 s, so the delay in blocks (`ceil(160 s /
/// max_expected_time_per_block)`) has passed for any
/// `max_expected_time_per_block` of 4 s or more. The other flows run
/// meanwhile.
const DELAY_OK_AFTER: i64 = 200;

/// An ICS-27 host channel of a flow.
#[derive(Debug, Default)]
pub(super) struct IcaFlow {
    /// The host's channel id and version (from the try event).
    chan: Option<String>,
    version: Option<String>,
    /// Packets the counterparty sent on it, in order.
    packets: Vec<ch::Packet>,
}

/// State of the flows.
#[derive(Debug, Default)]
pub(super) struct Flows {
    delay_conn: Option<String>,
    delay_chan: Option<String>,
    delay_packet: Option<ch::Packet>,
    /// The packet's commitment proof at the height the client was updated
    /// to, and that height.
    delay_proof: Option<(Vec<u8>, i64)>,
    /// Block time of the relay after the time jump.
    delay_jump_at: Option<i64>,
    pk_chan: Option<String>,
    pk_packet: Option<ch::Packet>,
    pk_timeout: Option<ch::Packet>,
    ica_json: IcaFlow,
    ica_proto: IcaFlow,
    /// The upgrade sequence of the last valid try.
    up_seq: u64,
}

fn need<T: Clone>(v: Option<&T>, what: &str) -> Result<T, String> {
    v.cloned().ok_or_else(|| format!("{what} was not created"))
}

fn changed(p: &ch::Packet, bad: PkBad) -> ch::Packet {
    let mut p = p.clone();
    match bad {
        PkBad::Data => p.data.push(b' '),
        PkBad::DstPort => p.destination_port = "transferx".into(),
    }
    p
}

/// The ICS-27 packet data of a `CosmosTx` (`InterchainAccountPacketData`
/// JSON).
fn ica_packet_data(tx: &[u8]) -> Vec<u8> {
    format!(
        r#"{{"data":"{}","memo":"","type":"TYPE_EXECUTE_TX"}}"#,
        base64_std(tx)
    )
    .into_bytes()
}

/// The `CosmosTx` bytes of `kind` signed by `ica`, sending to `other`.
fn ica_tx(kind: IcaPkt, ica: &str, other: &str) -> Vec<u8> {
    match kind {
        IcaPkt::JsonNonMsg => format!(
            r#"{{"messages":[{{"@type":"/cosmos.auth.v1beta1.BaseAccount","address":"{ica}","account_number":"0","sequence":"0"}}]}}"#
        )
        .into_bytes(),
        IcaPkt::JsonNullElement => format!(
            r#"{{"messages":[{{"@type":"/cosmos.gov.v1.MsgSubmitProposal","messages":[null],"initial_deposit":[],"proposer":"{ica}","metadata":"","title":"t","summary":"s","expedited":false}}]}}"#
        )
        .into_bytes(),
        IcaPkt::JsonSend => format!(
            r#"{{"messages":[{{"@type":"/cosmos.bank.v1beta1.MsgSend","from_address":"{ica}","to_address":"{other}","amount":[{{"denom":"utia","amount":"1"}}]}}]}}"#
        )
        .into_bytes(),
        IcaPkt::ProtoBadUtf8 => {
            // `MsgSend` by hand: prost strings cannot hold invalid UTF-8.
            let mut coin = Vec::new();
            prost::encoding::string::encode(1, &"utia".to_owned(), &mut coin);
            prost::encoding::string::encode(2, &"1".to_owned(), &mut coin);
            let mut send = Vec::new();
            prost::encoding::bytes::encode(1, &vec![0xff, 0xfe], &mut send);
            prost::encoding::string::encode(2, &other.to_owned(), &mut send);
            prost::encoding::bytes::encode(3, &coin, &mut send);
            let any = Any {
                type_url: "/cosmos.bank.v1beta1.MsgSend".into(),
                value: send,
            };
            let mut tx = Vec::new();
            prost::encoding::message::encode(1, &any, &mut tx);
            tx
        }
    }
}

fn commitment_key(p: &ch::Packet) -> String {
    format!(
        "commitments/ports/{}/channels/{}/sequences/{}",
        p.source_port, p.source_channel, p.sequence
    )
}

fn receipt_key(p: &ch::Packet) -> String {
    format!(
        "receipts/ports/{}/channels/{}/sequences/{}",
        p.destination_port, p.destination_channel, p.sequence
    )
}

fn channel_key(port: &str, chan: &str) -> String {
    format!("channelEnds/ports/{port}/channels/{chan}")
}

impl IcaChan {
    const fn port(self) -> &'static str {
        match self {
            Self::Json => ICA_JSON_PORT,
            Self::Proto => ICA_PROTO_PORT,
        }
    }

    const fn cp_chan(self) -> &'static str {
        match self {
            Self::Json => ICA_JSON_CHAN,
            Self::Proto => ICA_PROTO_CHAN,
        }
    }

    const fn ordering(self) -> ch::Order {
        match self {
            Self::Json => ch::Order::Ordered,
            Self::Proto => ch::Order::Unordered,
        }
    }

    const fn encoding(self) -> &'static str {
        match self {
            Self::Json => "proto3json",
            Self::Proto => "proto3",
        }
    }
}

impl Driver {
    /// Extra seconds the next block's time jumps (the delayed-connection
    /// relay whose delay time passed while its delay in blocks did not).
    #[must_use]
    pub fn client_campaign_time_jump(&self) -> i64 {
        let next = crate::ibcclient::catalogue()
            .get(self.client.next)
            .map(|c| c.op);
        if self.client_required
            && self.client.pending.is_none()
            && next == Some(crate::ibcclient::Op::Flow(Flow::DelayRecvHeight))
        {
            crate::ibcclient::DELAY_JUMP
        } else {
            0
        }
    }

    fn ica_flow(&mut self, k: IcaChan) -> &mut IcaFlow {
        match k {
            IcaChan::Json => &mut self.flows.ica_json,
            IcaChan::Proto => &mut self.flows.ica_proto,
        }
    }

    /// Commits the counterparty block and returns its height with the
    /// update of the main client to it.
    fn flow_commit(&mut self, c: &StepCtx<'_>) -> (i64, Vec<Any>) {
        let h = self.cp.commit(c.now - 1);
        let msgs = self
            .exact_update_at(&c.signer, h, self.trusted)
            .into_iter()
            .collect();
        (h, msgs)
    }

    /// Records the ids and packets a landed step created.
    pub(super) fn flow_done(
        &mut self,
        w: Flow,
        r: &celestia_proto::celestia_core_proto::abci::ExecTxResult,
    ) {
        let event = |ty: &str| r.events.iter().find(|e| e.r#type == ty);
        match w {
            Flow::DelayConnInit => {
                self.flows.delay_conn =
                    event("connection_open_init").and_then(|e| attr(e, "connection_id"));
            }
            Flow::DelayChanTry => {
                self.flows.delay_chan =
                    event("channel_open_try").and_then(|e| attr(e, "channel_id"));
            }
            Flow::PkChanTry => {
                self.flows.pk_chan = event("channel_open_try").and_then(|e| attr(e, "channel_id"));
            }
            Flow::PkSend => self.flows.pk_packet = event("send_packet").and_then(packet_of),
            Flow::PkSendTimeout => {
                self.flows.pk_timeout = event("send_packet").and_then(packet_of);
            }
            Flow::IcaOpenTry(k) => {
                let e = event("channel_open_try");
                let f = self.ica_flow(k);
                f.chan = e.and_then(|e| attr(e, "channel_id"));
                f.version = e.and_then(|e| attr(e, "version"));
            }
            _ => {}
        }
    }

    /// The messages of flow step `w` (`Ok(None)`: not yet).
    #[expect(
        clippy::too_many_lines,
        reason = "one match arm per flow step, in relay order"
    )]
    pub(super) fn flow_step(
        &mut self,
        c: &StepCtx<'_>,
        w: Flow,
    ) -> Result<Option<Vec<Any>>, String> {
        let signer = c.signer.clone();
        let a_client = need(self.a_client.as_ref(), "the main client")?;
        let a_conn = need(self.a_conn.as_ref(), "the main connection")?;
        let msgs = match w {
            Flow::DelayConnInit => vec![Any::pack(&conn::MsgConnectionOpenInit {
                client_id: a_client,
                counterparty: Some(conn::Counterparty {
                    client_id: CP_CLIENT.into(),
                    connection_id: String::new(),
                    prefix: Some(MerklePrefix {
                        key_prefix: b"ibc".to_vec(),
                    }),
                }),
                version: None,
                delay_period: DELAY_PERIOD,
                signer,
            })],
            Flow::DelayConnAck => {
                let d_conn = need(self.flows.delay_conn.as_ref(), "the delayed connection")?;
                self.cp.put_connection_delay(
                    CP_DELAY_CONN,
                    conn::State::Tryopen as i32,
                    &a_client,
                    &d_conn,
                    DELAY_PERIOD,
                );
                let (h, mut msgs) = self.flow_commit(c);
                msgs.push(Any::pack(&conn::MsgConnectionOpenAck {
                    connection_id: d_conn,
                    counterparty_connection_id: CP_DELAY_CONN.into(),
                    version: Some(conn::Version {
                        identifier: "1".into(),
                        features: vec!["ORDER_ORDERED".into(), "ORDER_UNORDERED".into()],
                    }),
                    client_state: Some(self.cp.client_state(h, TRUSTING)),
                    proof_height: proof_height(h),
                    proof_try: self.cp.proof(&format!("connections/{CP_DELAY_CONN}")),
                    proof_client: vec![1],
                    proof_consensus: vec![1],
                    consensus_height: proof_height(h),
                    signer,
                    host_consensus_state_proof: Vec::new(),
                }));
                msgs
            }
            Flow::DelayChanTry | Flow::PkChanTry => {
                let (conn_id, cp_conn, cp_chan) = match w {
                    Flow::DelayChanTry => (
                        need(self.flows.delay_conn.as_ref(), "the delayed connection")?,
                        CP_DELAY_CONN,
                        CP_DELAY_CHAN,
                    ),
                    _ => (a_conn, CP_CONNECTION, CP_PK_CHAN),
                };
                self.cp.put_channel_end(
                    "transfer",
                    cp_chan,
                    &ch::Channel {
                        state: ch::State::Init as i32,
                        ordering: ch::Order::Unordered as i32,
                        counterparty: Some(ch::Counterparty {
                            port_id: "transfer".into(),
                            channel_id: String::new(),
                        }),
                        connection_hops: vec![cp_conn.into()],
                        version: "ics20-1".into(),
                        upgrade_sequence: 0,
                    },
                );
                let (h, mut msgs) = self.flow_commit(c);
                msgs.push(Any::pack(&ch::MsgChannelOpenTry {
                    port_id: "transfer".into(),
                    previous_channel_id: String::new(),
                    channel: Some(ch::Channel {
                        state: ch::State::Tryopen as i32,
                        ordering: ch::Order::Unordered as i32,
                        counterparty: Some(ch::Counterparty {
                            port_id: "transfer".into(),
                            channel_id: cp_chan.into(),
                        }),
                        connection_hops: vec![conn_id],
                        version: String::new(),
                        upgrade_sequence: 0,
                    }),
                    counterparty_version: "ics20-1".into(),
                    proof_init: self.cp.proof(&channel_key("transfer", cp_chan)),
                    proof_height: proof_height(h),
                    signer,
                }));
                msgs
            }
            Flow::DelayChanConfirm | Flow::PkChanConfirm => {
                let (chan, cp_conn, cp_chan) = match w {
                    Flow::DelayChanConfirm => (
                        need(self.flows.delay_chan.as_ref(), "the delayed channel")?,
                        CP_DELAY_CONN,
                        CP_DELAY_CHAN,
                    ),
                    _ => (
                        need(self.flows.pk_chan.as_ref(), "the packet channel")?,
                        CP_CONNECTION,
                        CP_PK_CHAN,
                    ),
                };
                self.put_transfer_end(cp_conn, cp_chan, &chan, ch::State::Open);
                let (h, mut msgs) = self.flow_commit(c);
                msgs.push(Any::pack(&ch::MsgChannelOpenConfirm {
                    port_id: "transfer".into(),
                    channel_id: chan,
                    proof_ack: self.cp.proof(&channel_key("transfer", cp_chan)),
                    proof_height: proof_height(h),
                    signer,
                }));
                msgs
            }
            Flow::DelayRecvNoProcessed => {
                let chan = need(self.flows.delay_chan.as_ref(), "the delayed channel")?;
                let mut p = ch::Packet {
                    sequence: 0,
                    source_port: "transfer".into(),
                    source_channel: CP_DELAY_CHAN.into(),
                    destination_port: "transfer".into(),
                    destination_channel: chan,
                    data: serde_json::json!({
                        "amount": "1",
                        "denom": "udelay",
                        "receiver": signer,
                        "sender": "cosmos1delaysender",
                    })
                    .to_string()
                    .into_bytes(),
                    timeout_height: None,
                    timeout_timestamp: u64::try_from(c.now + 30 * 86_400).unwrap_or(0)
                        * 1_000_000_000,
                };
                self.cp.send(&mut p);
                // Proved at a height whose consensus state the client never
                // stores: the update below skips it.
                let skipped = self.cp.commit(c.now - 2);
                let proof = self.cp.proof(&commitment_key(&p));
                let (_, mut msgs) = self.flow_commit(c);
                msgs.push(Any::pack(&ch::MsgRecvPacket {
                    packet: Some(p.clone()),
                    proof_commitment: proof,
                    proof_height: proof_height(skipped),
                    signer,
                }));
                self.flows.delay_packet = Some(p);
                msgs
            }
            Flow::DelayUpdate => {
                let p = need(self.flows.delay_packet.as_ref(), "the delayed packet")?;
                let (h, msgs) = self.flow_commit(c);
                self.flows.delay_proof = Some((self.cp.proof(&commitment_key(&p)), h));
                msgs
            }
            Flow::DelayRecvEarly | Flow::DelayRecvHeight | Flow::DelayRecvOk => {
                let p = need(self.flows.delay_packet.as_ref(), "the delayed packet")?;
                let (proof, h) = need(self.flows.delay_proof.as_ref(), "the delayed update")?;
                match w {
                    Flow::DelayRecvHeight => self.flows.delay_jump_at = Some(c.now),
                    Flow::DelayRecvOk => {
                        let jump = need(self.flows.delay_jump_at.as_ref(), "the time jump")?;
                        if c.now < jump + DELAY_OK_AFTER {
                            return Ok(None);
                        }
                    }
                    _ => {}
                }
                vec![Any::pack(&ch::MsgRecvPacket {
                    packet: Some(p),
                    proof_commitment: proof,
                    proof_height: proof_height(h),
                    signer,
                })]
            }
            Flow::PkSend | Flow::PkSendTimeout => {
                let chan = need(self.flows.pk_chan.as_ref(), "the packet channel")?;
                let secs = if w == Flow::PkSend { 86_400 } else { 20 };
                vec![Any::pack(
                    &celestia_proto::ibc::applications::transfer::v1::MsgTransfer {
                        source_port: "transfer".into(),
                        source_channel: chan,
                        token: Some(celestia_proto::cosmos::base::v1beta1::Coin {
                            denom: "utia".into(),
                            amount: "1".into(),
                        }),
                        sender: signer,
                        receiver: "cosmos1flowreceiver".into(),
                        timeout_height: None,
                        timeout_timestamp: u64::try_from(c.now + secs).unwrap_or(0) * 1_000_000_000,
                        memo: String::new(),
                    },
                )]
            }
            Flow::PkAck(_) | Flow::PkAckBad(_) => {
                let p = need(self.flows.pk_packet.as_ref(), "the packet")?;
                let ack: &[u8] = match w {
                    Flow::PkAck(text) => text.as_bytes(),
                    _ => br#"{"result":"AQ=="}"#,
                };
                self.cp.write_ack(&p, ack);
                let (h, mut msgs) = self.flow_commit(c);
                let proof_acked = self.cp.proof(&format!(
                    "acks/ports/{}/channels/{}/sequences/{}",
                    p.destination_port, p.destination_channel, p.sequence
                ));
                let packet = match w {
                    Flow::PkAckBad(bad) => changed(&p, bad),
                    _ => p,
                };
                msgs.push(Any::pack(&ch::MsgAcknowledgement {
                    packet: Some(packet),
                    acknowledgement: ack.to_vec(),
                    proof_acked,
                    proof_height: proof_height(h),
                    signer,
                }));
                msgs
            }
            Flow::PkTimeout(bad) => {
                let p = need(self.flows.pk_timeout.as_ref(), "the timed-out packet")?;
                // The counterparty block proving the timeout is after it.
                let timeout = i64::try_from(p.timeout_timestamp / 1_000_000_000).unwrap_or(0);
                if c.now - 1 <= timeout {
                    return Ok(None);
                }
                let (h, mut msgs) = self.flow_commit(c);
                msgs.push(Any::pack(&ch::MsgTimeout {
                    next_sequence_recv: p.sequence,
                    proof_unreceived: self.cp.proof(&receipt_key(&p)),
                    packet: Some(changed(&p, bad)),
                    proof_height: proof_height(h),
                    signer,
                }));
                msgs
            }
            Flow::PkTimeoutOnClose(_) | Flow::PkTimeoutOnCloseOk => {
                let p = need(self.flows.pk_timeout.as_ref(), "the timed-out packet")?;
                let chan = need(self.flows.pk_chan.as_ref(), "the packet channel")?;
                self.put_transfer_end(CP_CONNECTION, CP_PK_CHAN, &chan, ch::State::Closed);
                let (h, mut msgs) = self.flow_commit(c);
                let packet = match w {
                    Flow::PkTimeoutOnClose(bad) => changed(&p, bad),
                    _ => p.clone(),
                };
                msgs.push(Any::pack(&ch::MsgTimeoutOnClose {
                    proof_unreceived: self.cp.proof(&receipt_key(&p)),
                    proof_close: self.cp.proof(&channel_key("transfer", CP_PK_CHAN)),
                    proof_height: proof_height(h),
                    next_sequence_recv: p.sequence,
                    packet: Some(packet),
                    signer,
                    counterparty_upgrade_sequence: 0,
                }));
                msgs
            }
            Flow::IcaOpenTry(k) => {
                let md = self.metadata("", k.encoding());
                self.ica_try_on(c, k, k.cp_chan(), &a_conn, &md)
            }
            Flow::IcaTryActive | Flow::IcaReopenTry => {
                let md = self.metadata("", IcaChan::Json.encoding());
                let cp_chan = if w == Flow::IcaTryActive {
                    ICA_JSON_ACTIVE_CHAN
                } else {
                    ICA_JSON_REOPEN_CHAN
                };
                self.ica_try_on(c, IcaChan::Json, cp_chan, &a_conn, &md)
            }
            Flow::IcaOpenConfirm(_) | Flow::IcaCloseConfirm => {
                let (k, state) = match w {
                    Flow::IcaOpenConfirm(k) => (k, ch::State::Open),
                    _ => (IcaChan::Json, ch::State::Closed),
                };
                let f = self.ica_flow(k);
                let chan = need(f.chan.as_ref(), "the ICS-27 channel")?;
                let version = need(f.version.as_ref(), "the ICS-27 version")?;
                self.cp.put_channel(
                    k.port(),
                    k.cp_chan(),
                    state as i32,
                    k.ordering() as i32,
                    "icahost",
                    &chan,
                    &version,
                );
                let (h, mut msgs) = self.flow_commit(c);
                let proof = self.cp.proof(&channel_key(k.port(), k.cp_chan()));
                msgs.push(if state == ch::State::Open {
                    Any::pack(&ch::MsgChannelOpenConfirm {
                        port_id: "icahost".into(),
                        channel_id: chan,
                        proof_ack: proof,
                        proof_height: proof_height(h),
                        signer,
                    })
                } else {
                    Any::pack(&ch::MsgChannelCloseConfirm {
                        port_id: "icahost".into(),
                        channel_id: chan,
                        proof_init: proof,
                        proof_height: proof_height(h),
                        signer,
                        counterparty_upgrade_sequence: 0,
                    })
                });
                msgs
            }
            Flow::UpTry(kind) => self.up_try(c, kind)?,
            Flow::UpConfirm(kind) => self.up_confirm(c, kind)?,
            Flow::UpCancel(kind) => self.up_cancel(c, kind)?,
            Flow::IcaRecv(k, kind) => {
                let p = self.ica_send(c, k, kind, None)?;
                self.ica_recv(c, &p)
            }
            Flow::IcaRecvOutOfOrder => {
                self.ica_send(c, IcaChan::Json, IcaPkt::JsonSend, None)?;
                let second = self.ica_send(c, IcaChan::Json, IcaPkt::JsonSend, None)?;
                self.ica_recv(c, &second)
            }
            Flow::IcaRecvRedundant => {
                let first = need(
                    self.flows.ica_json.packets.first(),
                    "the first ICS-27 packet",
                )?;
                self.ica_recv(c, &first)
            }
            Flow::IcaRecvSkipped(kind) => {
                let skipped = need(
                    self.flows.ica_json.packets.get(1),
                    "the skipped ICS-27 packet",
                )?;
                let p = self.ica_send(c, IcaChan::Json, kind, Some(skipped.sequence))?;
                self.ica_recv(c, &p)
            }
        };
        Ok(Some(msgs))
    }

    /// The upgrade flow's channel (the `proto3` ICS-27 channel), its
    /// version and the version it is upgraded to (`proto3json`).
    fn up_chan(&self) -> Result<(String, String, String), String> {
        let f = &self.flows.ica_proto;
        let chan = need(f.chan.as_ref(), "the ICS-27 channel")?;
        let version = need(f.version.as_ref(), "the ICS-27 version")?;
        let new = version.replace(r#""encoding":"proto3""#, r#""encoding":"proto3json""#);
        Ok((chan, version, new))
    }

    /// The counterparty's end of the upgrade flow's channel at `seq`.
    fn up_cp_end(chan: &str, version: &str, state: ch::State, seq: u64) -> ch::Channel {
        ch::Channel {
            state: state as i32,
            ordering: ch::Order::Unordered as i32,
            counterparty: Some(ch::Counterparty {
                port_id: "icahost".into(),
                channel_id: chan.into(),
            }),
            connection_hops: vec![CP_CONNECTION.into()],
            version: version.into(),
            upgrade_sequence: seq,
        }
    }

    /// The fields the counterparty proposes.
    fn up_fields(version: &str) -> ch::UpgradeFields {
        ch::UpgradeFields {
            ordering: ch::Order::Unordered as i32,
            connection_hops: vec![CP_CONNECTION.into()],
            version: version.into(),
        }
    }

    fn up_try(&mut self, c: &StepCtx<'_>, kind: UpTry) -> Result<Vec<Any>, String> {
        let (chan, version, new) = self.up_chan()?;
        let a_conn = need(self.a_conn.as_ref(), "the main connection")?;
        let d_conn = need(self.flows.delay_conn.as_ref(), "the delayed connection")?;
        let seq = match kind {
            UpTry::Valid(seq) => seq,
            _ => 1,
        };
        let (fields, hops) = match kind {
            UpTry::Identical => (Self::up_fields(&version), vec![a_conn]),
            UpTry::UnknownConn => (Self::up_fields(&new), vec!["connection-999".into()]),
            UpTry::CpHop => (Self::up_fields(&new), vec![d_conn]),
            UpTry::Valid(_) => (Self::up_fields(&new), vec![a_conn]),
        };
        let up_key =
            format!("channelUpgrades/upgrades/ports/{ICA_PROTO_PORT}/channels/{ICA_PROTO_CHAN}");
        self.cp.put_channel_end(
            ICA_PROTO_PORT,
            ICA_PROTO_CHAN,
            &Self::up_cp_end(&chan, &version, ch::State::Open, seq),
        );
        self.cp.put_gogo(
            &up_key,
            &ch::Upgrade {
                fields: Some(fields.clone()),
                timeout: Some(ch::Timeout::default()),
                next_sequence_send: 0,
            },
        );
        let (h, mut msgs) = self.flow_commit(c);
        msgs.push(Any::pack(&ch::MsgChannelUpgradeTry {
            port_id: "icahost".into(),
            channel_id: chan,
            proposed_upgrade_connection_hops: hops,
            counterparty_upgrade_fields: Some(fields),
            counterparty_upgrade_sequence: seq,
            proof_channel: self.cp.proof(&channel_key(ICA_PROTO_PORT, ICA_PROTO_CHAN)),
            proof_upgrade: self.cp.proof(&up_key),
            proof_height: proof_height(h),
            signer: c.signer.clone(),
        }));
        if let UpTry::Valid(seq) = kind {
            self.flows.up_seq = seq;
        }
        Ok(msgs)
    }

    fn up_confirm(&mut self, c: &StepCtx<'_>, kind: UpConfirm) -> Result<Vec<Any>, String> {
        let (chan, version, new) = self.up_chan()?;
        let seq = self.flows.up_seq;
        let mut fields = Self::up_fields(&new);
        let mut timeout = ch::Timeout {
            height: Some(Height::default()),
            timestamp: u64::try_from(c.now + 3600).unwrap_or(0) * 1_000_000_000,
        };
        match kind {
            UpConfirm::Version => fields.version = "ics20-9".into(),
            UpConfirm::Ordering => fields.ordering = ch::Order::Ordered as i32,
            UpConfirm::TimeoutHeight => {
                timeout = ch::Timeout {
                    height: Some(Height {
                        revision_number: 0,
                        revision_height: 1,
                    }),
                    timestamp: 0,
                };
            }
            UpConfirm::Valid => {}
        }
        let upgrade = ch::Upgrade {
            fields: Some(fields),
            timeout: Some(timeout),
            next_sequence_send: 1,
        };
        let up_key =
            format!("channelUpgrades/upgrades/ports/{ICA_PROTO_PORT}/channels/{ICA_PROTO_CHAN}");
        self.cp.put_channel_end(
            ICA_PROTO_PORT,
            ICA_PROTO_CHAN,
            &Self::up_cp_end(&chan, &version, ch::State::Flushing, seq),
        );
        self.cp.put_gogo(&up_key, &upgrade);
        let (h, mut msgs) = self.flow_commit(c);
        msgs.push(Any::pack(&ch::MsgChannelUpgradeConfirm {
            port_id: "icahost".into(),
            channel_id: chan,
            counterparty_channel_state: ch::State::Flushing as i32,
            counterparty_upgrade: Some(upgrade),
            proof_channel: self.cp.proof(&channel_key(ICA_PROTO_PORT, ICA_PROTO_CHAN)),
            proof_upgrade: self.cp.proof(&up_key),
            proof_height: proof_height(h),
            signer: c.signer.clone(),
        }));
        Ok(msgs)
    }

    fn up_cancel(&mut self, c: &StepCtx<'_>, kind: UpCancel) -> Result<Vec<Any>, String> {
        let (chan, _, _) = self.up_chan()?;
        let seq = match kind {
            UpCancel::Stale => self.flows.up_seq - 1,
            UpCancel::Later => self.flows.up_seq + 1,
            UpCancel::EmptyProof | UpCancel::Valid => self.flows.up_seq,
        };
        let receipt = ch::ErrorReceipt {
            sequence: seq,
            message: "fuzz: upgrade cancelled".into(),
        };
        let key = format!(
            "channelUpgrades/upgradeError/ports/{ICA_PROTO_PORT}/channels/{ICA_PROTO_CHAN}"
        );
        self.cp.put_gogo(&key, &receipt);
        let (h, mut msgs) = self.flow_commit(c);
        let proof = if kind == UpCancel::EmptyProof {
            Vec::new()
        } else {
            self.cp.proof(&key)
        };
        msgs.push(Any::pack(&ch::MsgChannelUpgradeCancel {
            port_id: "icahost".into(),
            channel_id: chan,
            error_receipt: Some(receipt),
            proof_error_receipt: proof,
            proof_height: proof_height(h),
            signer: c.signer.clone(),
        }));
        Ok(msgs)
    }

    /// The counterparty's transfer channel end `cp_chan` over `cp_conn`
    /// facing the chain under test's `chan`.
    fn put_transfer_end(&mut self, cp_conn: &str, cp_chan: &str, chan: &str, state: ch::State) {
        self.cp.put_channel_end(
            "transfer",
            cp_chan,
            &ch::Channel {
                state: state as i32,
                ordering: ch::Order::Unordered as i32,
                counterparty: Some(ch::Counterparty {
                    port_id: "transfer".into(),
                    channel_id: chan.into(),
                }),
                connection_hops: vec![cp_conn.into()],
                version: "ics20-1".into(),
                upgrade_sequence: 0,
            },
        );
    }

    /// A host `MsgChannelOpenTry` proving a new counterparty INIT channel
    /// `cp_chan` on `k`'s port with metadata `md`.
    fn ica_try_on(
        &mut self,
        c: &StepCtx<'_>,
        k: IcaChan,
        cp_chan: &str,
        a_conn: &str,
        md: &str,
    ) -> Vec<Any> {
        self.cp.put_channel(
            k.port(),
            cp_chan,
            ch::State::Init as i32,
            k.ordering() as i32,
            "icahost",
            "",
            md,
        );
        let (h, mut msgs) = self.flow_commit(c);
        msgs.push(Any::pack(&ch::MsgChannelOpenTry {
            port_id: "icahost".into(),
            previous_channel_id: String::new(),
            channel: Some(ch::Channel {
                state: ch::State::Tryopen as i32,
                ordering: k.ordering() as i32,
                counterparty: Some(ch::Counterparty {
                    port_id: k.port().into(),
                    channel_id: cp_chan.into(),
                }),
                connection_hops: vec![a_conn.into()],
                version: String::new(),
                upgrade_sequence: 0,
            }),
            counterparty_version: md.into(),
            proof_init: self.cp.proof(&channel_key(k.port(), cp_chan)),
            proof_height: proof_height(h),
            signer: c.signer.clone(),
        }));
        msgs
    }

    /// The counterparty sends (or, with `sequence`, rewrites) an ICS-27
    /// packet of `kind` on `k`'s channel.
    fn ica_send(
        &mut self,
        c: &StepCtx<'_>,
        k: IcaChan,
        kind: IcaPkt,
        sequence: Option<u64>,
    ) -> Result<ch::Packet, String> {
        let f = self.ica_flow(k);
        let chan = need(f.chan.as_ref(), "the ICS-27 channel")?;
        let version = need(f.version.as_ref(), "the ICS-27 version")?;
        let ica = serde_json::from_str::<serde_json::Value>(&version)
            .ok()
            .and_then(|v| v["address"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let mut p = ch::Packet {
            sequence: sequence.unwrap_or(0),
            source_port: k.port().into(),
            source_channel: k.cp_chan().into(),
            destination_port: "icahost".into(),
            destination_channel: chan,
            data: ica_packet_data(&ica_tx(kind, &ica, &c.signer)),
            timeout_height: None,
            timeout_timestamp: u64::try_from(c.now + 30 * 86_400).unwrap_or(0) * 1_000_000_000,
        };
        self.cp.send(&mut p);
        if sequence.is_none() {
            self.ica_flow(k).packets.push(p.clone());
        }
        Ok(p)
    }

    /// `MsgRecvPacket` of `p` at a new counterparty height.
    fn ica_recv(&mut self, c: &StepCtx<'_>, p: &ch::Packet) -> Vec<Any> {
        let (h, mut msgs) = self.flow_commit(c);
        msgs.push(Any::pack(&ch::MsgRecvPacket {
            packet: Some(p.clone()),
            proof_commitment: self.cp.proof(&commitment_key(p)),
            proof_height: proof_height(h),
            signer: c.signer.clone(),
        }));
        msgs
    }
}
