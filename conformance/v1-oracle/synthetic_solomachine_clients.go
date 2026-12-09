package main

// Blocks 13 to 16 of the solo machine chain (synthetic_solomachine.go).
// After block 12, 06-solomachine-0 is at sequence 7; 06-solomachine-1
// (multisig key) and 06-solomachine-2 (ed25519 key) are at sequence 1.
//
//	13 MsgUpdateClient: failing headers (stale sequence, early timestamp,
//	   bad signature, sequence 0, no signature, no key, a misbehaviour);
//	   06-solomachine-0 rotates to another key and diversifier at a later
//	   timestamp (sequence 8); 06-solomachine-1 updates with a multisig
//	   signature.
//	14 MsgSubmitMisbehaviour: failing ones (sequence 0, equal data, client
//	   ID mismatch, no signature, bad signature, HEADER data, garbage data),
//	   then 06-solomachine-2 is frozen; an update, a misbehaviour and an
//	   upgrade of the frozen client fail, and an upgrade of
//	   06-solomachine-1 fails.
//	15 MsgAcknowledgement of packet 1: an old-key proof fails, then an
//	   error acknowledgement refunds alice (sequence 9). sm-t-send
//	   transfers with a timeout timestamp before the rotated timestamp.
//	16 MsgTimeout of that packet: at 0-8 no consensus state, at 0-7 the
//	   receipt absence proof is at a stale sequence.

import (
	"fmt"
	"time"

	proto "github.com/gogo/protobuf/proto"

	sdkcodec "github.com/cosmos/cosmos-sdk/codec"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdked25519 "github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	kmultisig "github.com/cosmos/cosmos-sdk/crypto/keys/multisig"
	cryptotypes "github.com/cosmos/cosmos-sdk/crypto/types"
	"github.com/cosmos/cosmos-sdk/crypto/types/multisig"
	"github.com/cosmos/cosmos-sdk/types/tx/signing"
	transfertypes "github.com/cosmos/ibc-go/v6/modules/apps/transfer/types"
	clienttypes "github.com/cosmos/ibc-go/v6/modules/core/02-client/types"
	connectiontypes "github.com/cosmos/ibc-go/v6/modules/core/03-connection/types"
	channeltypes "github.com/cosmos/ibc-go/v6/modules/core/04-channel/types"
	commitmenttypes "github.com/cosmos/ibc-go/v6/modules/core/23-commitment/types"
	host "github.com/cosmos/ibc-go/v6/modules/core/24-host"
	solomachine "github.com/cosmos/ibc-go/v6/modules/light-clients/06-solomachine/types"
	ibctm "github.com/cosmos/ibc-go/v6/modules/light-clients/07-tendermint/types"
)

const (
	// soloRotated is 06-solomachine-0's diversifier from block 13.
	soloRotated = "rotated"
	// soloRotatedTime is its timestamp from block 13.
	soloRotatedTime = ibcSoloTimestamp + 100
	// soloTimeout is the timeout timestamp of sm-t-send's transfer.
	soloTimeout     = ibcSoloTimestamp + 50
	soloMultiClient = "06-solomachine-1"
	soloEdClient    = "06-solomachine-2"
)

func soloEdKey() cryptotypes.PrivKey {
	return sdked25519.GenPrivKeyFromSecret([]byte("celestia-rs synthetic ed25519 solo machine"))
}

func soloMultiKeys() []cryptotypes.PubKey {
	return []cryptotypes.PubKey{ibcSoloKey().PubKey(), soloOtherKey().PubKey()}
}

// soloSignData is the marshaled single signature data of bz by key.
func soloSignData(cdc sdkcodec.BinaryCodec, key cryptotypes.PrivKey, bz []byte) ([]byte, error) {
	sig, err := key.Sign(bz)
	if err != nil {
		return nil, err
	}
	return cdc.Marshal(signing.SignatureDataToProto(&signing.SingleSignatureData{Signature: sig}))
}

// soloMultiSignData is the 2-of-2 multisig signature data of bz.
func soloMultiSignData(cdc sdkcodec.BinaryCodec, bz []byte) ([]byte, error) {
	keys := soloMultiKeys()
	data := multisig.NewMultisig(len(keys))
	for _, k := range []cryptotypes.PrivKey{ibcSoloKey(), soloOtherKey()} {
		sig, err := k.Sign(bz)
		if err != nil {
			return nil, err
		}
		if err := multisig.AddSignatureFromPubKey(data, &signing.SingleSignatureData{Signature: sig}, k.PubKey(), keys); err != nil {
			return nil, err
		}
	}
	return cdc.Marshal(signing.SignatureDataToProto(data))
}

// soloHeader is a header at sequence and timestamp rotating to pub and
// diversifier, signed by sign (nil: no signature).
func soloHeader(cdc sdkcodec.BinaryCodec, sequence, timestamp uint64, pub cryptotypes.PubKey, diversifier string,
	sign func([]byte) ([]byte, error),
) (*solomachine.Header, error) {
	h := &solomachine.Header{Sequence: sequence, Timestamp: timestamp, NewDiversifier: diversifier}
	if pub != nil {
		pk, err := codectypes.NewAnyWithValue(pub)
		if err != nil {
			return nil, err
		}
		h.NewPublicKey = pk
	}
	if sign == nil {
		return h, nil
	}
	bz, err := solomachine.HeaderSignBytes(cdc, h)
	if err != nil {
		return nil, err
	}
	if h.Signature, err = sign(bz); err != nil {
		return nil, err
	}
	return h, nil
}

// soloUpdate is from's MsgUpdateClient of clientID with the header field
// h (packed as is: a misbehaviour is no v6 exported.Header).
func soloUpdate(b *txBuilder, from, clientID string, h proto.Message) error {
	header, err := codectypes.NewAnyWithValue(h)
	if err != nil {
		return err
	}
	return b.msg(&clienttypes.MsgUpdateClient{ClientId: clientID, Header: header, Signer: b.addr(from).String()}, big...)
}

// soloConnData is the CONNECTION data of a connection end at path.
func soloConnData(cdc sdkcodec.BinaryCodec, conn string) ([]byte, error) {
	path, err := ibcPrefixed(host.ConnectionPath(conn))
	if err != nil {
		return nil, err
	}
	return solomachine.ConnectionStateDataBytes(cdc, path, connectiontypes.NewConnectionEnd(connectiontypes.INIT, "07-tendermint-9",
		connectiontypes.NewCounterparty("07-tendermint-9", "", commitmenttypes.NewMerklePrefix([]byte("ibc"))), nil, 0))
}

// soloSigAndData signs data of dataType for a misbehaviour at sequence
// with the ed25519 key and the client's diversifier.
func soloSigAndData(cdc sdkcodec.BinaryCodec, key cryptotypes.PrivKey, sequence uint64, dataType solomachine.DataType, data []byte) (*solomachine.SignatureAndData, error) {
	bz, err := solomachine.MisbehaviourSignBytes(cdc, sequence, ibcSoloTimestamp, ibcSoloDiversifier, dataType, data)
	if err != nil {
		return nil, err
	}
	sig, err := soloSignData(cdc, key, bz)
	if err != nil {
		return nil, err
	}
	return &solomachine.SignatureAndData{Signature: sig, DataType: dataType, Data: data, Timestamp: ibcSoloTimestamp}, nil
}

// soloMisbehaviour is a misbehaviour of 06-solomachine-2 at sequence 1
// over two connection ends; edit changes it.
func soloMisbehaviour(cdc sdkcodec.BinaryCodec, edit func(m *solomachine.Misbehaviour) error) (*solomachine.Misbehaviour, error) {
	one, err := soloConnData(cdc, "connection-a")
	if err != nil {
		return nil, err
	}
	two, err := soloConnData(cdc, "connection-b")
	if err != nil {
		return nil, err
	}
	s1, err := soloSigAndData(cdc, soloEdKey(), 1, solomachine.CONNECTION, one)
	if err != nil {
		return nil, err
	}
	s2, err := soloSigAndData(cdc, soloEdKey(), 1, solomachine.CONNECTION, two)
	if err != nil {
		return nil, err
	}
	m := &solomachine.Misbehaviour{ClientId: soloEdClient, Sequence: 1, SignatureOne: s1, SignatureTwo: s2}
	if edit != nil {
		if err := edit(m); err != nil {
			return nil, err
		}
	}
	return m, nil
}

func soloSubmit(b *txBuilder, from, clientID string, m *solomachine.Misbehaviour) error {
	msg, err := clienttypes.NewMsgSubmitMisbehaviour(clientID, m, b.addr(from).String())
	if err != nil {
		return err
	}
	return b.msg(msg, big...)
}

// soloHostPacket is the host chain's transfer packet `sequence` of amount
// utia from alice.
func soloHostPacket(b *txBuilder, sequence uint64, amount int64, timeout uint64) channeltypes.Packet {
	data := transfertypes.NewFungibleTokenPacketData("utia", fmt.Sprint(amount), b.addr("alice").String(), ibcTransferRecipient, "")
	return channeltypes.NewPacket(data.GetBytes(), sequence, transfertypes.PortID, ibcSoloHostChannel,
		transfertypes.PortID, ibcSoloChannel, clienttypes.ZeroHeight(), timeout)
}

// soloRotatedProof signs bz for the rotated 06-solomachine-0 by key.
func soloRotatedProof(cdc sdkcodec.BinaryCodec, key cryptotypes.PrivKey, bz []byte) ([]byte, error) {
	return soloProof(cdc, key, bz, soloRotatedTime, false)
}

func soloClientTxs(b *txBuilder) error {
	cdc := b.app.AppCodec()
	switch b.height {
	case 13:
		return soloUpdates(b, cdc)
	case 14:
		return soloMisbehaviours(b, cdc)
	case 15:
		packet := soloHostPacket(b, 1, 1_000, ibcPacketTimeout)
		ack := channeltypes.NewErrorAcknowledgement(fmt.Errorf("refused")).Acknowledgement()
		path, err := ibcPrefixed(host.PacketAcknowledgementPath(packet.DestinationPort, packet.DestinationChannel, packet.Sequence))
		if err != nil {
			return err
		}
		bz, err := solomachine.PacketAcknowledgementSignBytes(cdc, 8, soloRotatedTime, soloRotated, path, ack)
		if err != nil {
			return err
		}
		for _, c := range []struct {
			from string
			key  cryptotypes.PrivKey
		}{{"sm-a-badsig", ibcSoloKey()}, {"sm-a-ok", soloOtherKey()}} {
			proof, err := soloRotatedProof(cdc, c.key, bz)
			if err != nil {
				return err
			}
			if err := b.msg(channeltypes.NewMsgAcknowledgement(packet, ack, proof, clienttypes.NewHeight(0, 8), b.addr(c.from).String()), big...); err != nil {
				return err
			}
		}
		return b.msg(transfertypes.NewMsgTransfer(transfertypes.PortID, ibcSoloHostChannel, utia(2_000)[0], b.addr("alice").String(),
			ibcTransferRecipient, clienttypes.ZeroHeight(), soloTimeout, ""), big...)
	case 16:
		packet := soloHostPacket(b, 2, 2_000, soloTimeout)
		path, err := ibcPrefixed(host.PacketReceiptPath(packet.DestinationPort, packet.DestinationChannel, packet.Sequence))
		if err != nil {
			return err
		}
		for _, c := range []struct {
			from     string
			sequence uint64
		}{{"sm-t-nocons", 8}, {"sm-t-seq", 7}} {
			bz, err := solomachine.PacketReceiptAbsenceSignBytes(cdc, c.sequence, soloRotatedTime, soloRotated, path)
			if err != nil {
				return err
			}
			proof, err := soloRotatedProof(cdc, soloOtherKey(), bz)
			if err != nil {
				return err
			}
			if err := b.msg(channeltypes.NewMsgTimeout(packet, 1, proof, clienttypes.NewHeight(0, c.sequence), b.addr(c.from).String()), big...); err != nil {
				return err
			}
		}
	}
	return nil
}

func soloUpdates(b *txBuilder, cdc sdkcodec.BinaryCodec) error {
	solo, other := ibcSoloKey(), soloOtherKey()
	by := func(k cryptotypes.PrivKey) func([]byte) ([]byte, error) {
		return func(bz []byte) ([]byte, error) { return soloSignData(cdc, k, bz) }
	}
	updates := []struct {
		from, client string
		sequence, ts uint64
		pub          cryptotypes.PubKey
		diversifier  string
		sign         func([]byte) ([]byte, error)
	}{
		{"sm-u-seq", ibcSoloHostClient, 6, ibcSoloTimestamp, solo.PubKey(), ibcSoloDiversifier, by(solo)},
		{"sm-u-early", ibcSoloHostClient, 7, ibcSoloTimestamp - 1, solo.PubKey(), ibcSoloDiversifier, by(solo)},
		{"sm-u-badsig", ibcSoloHostClient, 7, soloRotatedTime, other.PubKey(), soloRotated, by(other)},
		{"sm-u-zero", ibcSoloHostClient, 0, soloRotatedTime, other.PubKey(), soloRotated, by(solo)},
		{"sm-u-nosig", ibcSoloHostClient, 7, soloRotatedTime, other.PubKey(), soloRotated, nil},
		{"sm-u-nokey", ibcSoloHostClient, 7, soloRotatedTime, nil, soloRotated, by(solo)},
		{"sm-u-ok", ibcSoloHostClient, 7, soloRotatedTime, other.PubKey(), soloRotated, by(solo)},
		{"sm-u-multi", soloMultiClient, 1, ibcSoloTimestamp, kmultisig.NewLegacyAminoPubKey(2, soloMultiKeys()), ibcSoloDiversifier,
			func(bz []byte) ([]byte, error) { return soloMultiSignData(cdc, bz) }},
	}
	for i, u := range updates {
		h, err := soloHeader(cdc, u.sequence, u.ts, u.pub, u.diversifier, u.sign)
		if err != nil {
			return err
		}
		if err := soloUpdate(b, u.from, u.client, h); err != nil {
			return err
		}
		// A misbehaviour in MsgUpdateClient, before the valid update.
		if i == 5 {
			m, err := soloMisbehaviour(cdc, nil)
			if err != nil {
				return err
			}
			if err := soloUpdate(b, "sm-u-mb", soloEdClient, m); err != nil {
				return err
			}
		}
	}
	return nil
}

func soloMisbehaviours(b *txBuilder, cdc sdkcodec.BinaryCodec) error {
	cases := []struct {
		from, client string
		edit         func(m *solomachine.Misbehaviour) error
	}{
		{"sm-m-seq0", soloEdClient, func(m *solomachine.Misbehaviour) error { m.Sequence = 0; return nil }},
		{"sm-m-samedata", soloEdClient, func(m *solomachine.Misbehaviour) error {
			s, err := soloSigAndData(cdc, ibcSoloKey(), 1, solomachine.CONNECTION, m.SignatureOne.Data)
			m.SignatureTwo = s
			return err
		}},
		{"sm-m-id", soloMultiClient, nil},
		{"sm-m-nosig", soloEdClient, func(m *solomachine.Misbehaviour) error { m.SignatureOne.Signature = nil; return nil }},
		{"sm-m-badsig", soloEdClient, func(m *solomachine.Misbehaviour) error {
			s, err := soloSigAndData(cdc, ibcSoloKey(), 1, solomachine.CONNECTION, m.SignatureOne.Data)
			m.SignatureOne = s
			return err
		}},
		{"sm-m-header", soloEdClient, func(m *solomachine.Misbehaviour) error {
			s, err := soloSigAndData(cdc, soloEdKey(), 1, solomachine.HEADER, m.SignatureTwo.Data)
			m.SignatureTwo = s
			return err
		}},
		{"sm-m-garbage", soloEdClient, func(m *solomachine.Misbehaviour) error {
			s, err := soloSigAndData(cdc, soloEdKey(), 1, solomachine.CONNECTION, []byte{0xff})
			m.SignatureOne = s
			return err
		}},
		{"sm-m-ok", soloEdClient, nil},
	}
	for _, c := range cases {
		m, err := soloMisbehaviour(cdc, c.edit)
		if err != nil {
			return err
		}
		if err := soloSubmit(b, c.from, c.client, m); err != nil {
			return err
		}
	}
	// The frozen client.
	h, err := soloHeader(cdc, 1, ibcSoloTimestamp, soloEdKey().PubKey(), ibcSoloDiversifier,
		func(bz []byte) ([]byte, error) { return soloSignData(cdc, soloEdKey(), bz) })
	if err != nil {
		return err
	}
	if err := soloUpdate(b, "sm-m-frozen-upd", soloEdClient, h); err != nil {
		return err
	}
	m, err := soloMisbehaviour(cdc, nil)
	if err != nil {
		return err
	}
	if err := soloSubmit(b, "sm-m-frozen-mb", soloEdClient, m); err != nil {
		return err
	}
	cons := ibctm.NewConsensusState(time.Unix(int64(ibcSoloTimestamp), 0).UTC(), commitmenttypes.NewMerkleRoot([]byte("root")), make([]byte, 32))
	for _, c := range []struct{ from, client string }{{"sm-g-up", soloMultiClient}, {"sm-g-frozen", soloEdClient}} {
		msg, err := clienttypes.NewMsgUpgradeClient(c.client, ibcSelfClientState(), cons, []byte{1}, []byte{1}, b.addr(c.from).String())
		if err != nil {
			return err
		}
		if err := b.msg(msg, big...); err != nil {
			return err
		}
	}
	return nil
}
