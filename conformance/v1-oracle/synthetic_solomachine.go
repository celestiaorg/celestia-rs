package main

// The solo machine synthetic chain (`-synthetic -chain solomachine-v1`): the
// IBC chain's channel to a solo machine (ibcchain.go, blocks 2 to 9) opened
// at app version 1, which the Rust legacy driver replays from genesis, then
// the ibc-go v6 06-solomachine checks that fail and succeed. The solo
// machine's client 06-solomachine-0 is at sequence 6 after block 9.
//
//	10 one failing transaction per case: packet proofs with a bad
//	   signature, a stale sequence, revision 1, an early timestamp,
//	   garbage bytes, no signature data and multisig data for a secp256k1
//	   key; MsgCreateClient with sequence 0, a 07-tendermint consensus
//	   state, a blank diversifier and timestamp 0. Then client creates with
//	   a multisig key (06-solomachine-1) and an ed25519 key
//	   (06-solomachine-2), and bob's ConnectionOpenInit (connection-1).
//	11 ConnectionOpenAck on connection-1 whose client state proof is
//	   signed by another key: its connection proof verifies (sequence 6)
//	   and then the transaction fails.
//	12 carol receives packet 2 (proof at sequence 6).
//	13 to 16: client updates, misbehaviour, upgrades, an acknowledgement
//	   and timeouts (synthetic_solomachine_clients.go).

import (
	"crypto/sha256"
	"time"

	sdkcodec "github.com/cosmos/cosmos-sdk/codec"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdked25519 "github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	kmultisig "github.com/cosmos/cosmos-sdk/crypto/keys/multisig"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	cryptotypes "github.com/cosmos/cosmos-sdk/crypto/types"
	"github.com/cosmos/cosmos-sdk/types/tx/signing"
	clienttypes "github.com/cosmos/ibc-go/v6/modules/core/02-client/types"
	connectiontypes "github.com/cosmos/ibc-go/v6/modules/core/03-connection/types"
	channeltypes "github.com/cosmos/ibc-go/v6/modules/core/04-channel/types"
	commitmenttypes "github.com/cosmos/ibc-go/v6/modules/core/23-commitment/types"
	host "github.com/cosmos/ibc-go/v6/modules/core/24-host"
	solomachine "github.com/cosmos/ibc-go/v6/modules/light-clients/06-solomachine/types"
	ibctm "github.com/cosmos/ibc-go/v6/modules/light-clients/07-tendermint/types"
)

const (
	soloHeights = 16
	// soloSequence is 06-solomachine-0's sequence after block 9.
	soloSequence = 6
)

// soloUsers are the chain's accounts: one per failing case.
var soloUsers = append(append([]string{}, syntheticUsers...),
	"sm-badsig", "sm-stale", "sm-revision", "sm-early", "sm-garbage", "sm-nosig", "sm-multidata",
	"sm-seq0", "sm-mismatch", "sm-blank", "sm-ts0", "sm-multikey", "sm-edkey", "sm-ack",
	// synthetic_solomachine_clients.go
	"sm-u-seq", "sm-u-early", "sm-u-badsig", "sm-u-zero", "sm-u-nosig", "sm-u-nokey", "sm-u-mb", "sm-u-ok", "sm-u-multi",
	"sm-m-seq0", "sm-m-samedata", "sm-m-id", "sm-m-nosig", "sm-m-badsig", "sm-m-header", "sm-m-garbage", "sm-m-ok",
	"sm-m-frozen-upd", "sm-m-frozen-mb", "sm-g-up", "sm-g-frozen",
	"sm-a-badsig", "sm-a-ok", "sm-t-send", "sm-t-nocons", "sm-t-seq")

var soloSpec = &chainSpec{
	heights:         soloHeights,
	upgradeHeightV2: 1_000,
	appVersion:      1,
	validators:      syntheticValidators,
	stakes:          syntheticStakes,
	users:           soloUsers,
	userBalance:     1_000_000_000_000,
	txs:             soloTxs,
	absent:          func(int64, int, int) bool { return false },
	noHandoff:       true,
}

// soloOtherKey signs the proofs that must fail signature verification.
func soloOtherKey() *secp256k1.PrivKey {
	seed := sha256.Sum256([]byte("celestia-rs synthetic other solo machine"))
	return &secp256k1.PrivKey{Key: seed[:]}
}

// soloProof wraps the signature data of signBytes by key into a proof at
// timestamp; multi wraps it as multisig signature data instead.
func soloProof(cdc sdkcodec.BinaryCodec, key cryptotypes.PrivKey, signBytes []byte, timestamp uint64, multi bool) ([]byte, error) {
	sig, err := key.Sign(signBytes)
	if err != nil {
		return nil, err
	}
	var data signing.SignatureData = &signing.SingleSignatureData{Signature: sig}
	if multi {
		data = &signing.MultiSignatureData{BitArray: cryptotypes.NewCompactBitArray(2), Signatures: []signing.SignatureData{data}}
	}
	sigData, err := cdc.Marshal(signing.SignatureDataToProto(data))
	if err != nil {
		return nil, err
	}
	return cdc.Marshal(&solomachine.TimestampedSignatureData{SignatureData: sigData, Timestamp: timestamp})
}

// soloPacketProof is the proof of packet's commitment at sequence.
func soloPacketProof(cdc sdkcodec.BinaryCodec, packet channeltypes.Packet, sequence uint64, key cryptotypes.PrivKey, timestamp uint64, multi bool) ([]byte, error) {
	path, err := ibcPrefixed(host.PacketCommitmentPath(packet.SourcePort, packet.SourceChannel, packet.Sequence))
	if err != nil {
		return nil, err
	}
	bz, err := solomachine.PacketCommitmentSignBytes(cdc, sequence, timestamp, ibcSoloDiversifier, path, channeltypes.CommitPacket(cdc, packet))
	if err != nil {
		return nil, err
	}
	return soloProof(cdc, key, bz, timestamp, multi)
}

// soloCreate is from's MsgCreateClient of a solo machine with key pub.
func soloCreate(b *txBuilder, from string, sequence uint64, pub cryptotypes.PubKey, diversifier string, timestamp uint64) error {
	pk, err := codectypes.NewAnyWithValue(pub)
	if err != nil {
		return err
	}
	cons := &solomachine.ConsensusState{PublicKey: pk, Diversifier: diversifier, Timestamp: timestamp}
	msg, err := clienttypes.NewMsgCreateClient(solomachine.NewClientState(sequence, cons, false), cons, b.addr(from).String())
	if err != nil {
		return err
	}
	return b.msg(msg, big...)
}

func soloTxs(b *txBuilder) error {
	cdc := b.app.AppCodec()
	switch {
	case b.height <= 9:
		return ibcTxs(b)
	case b.height == 10:
		packet := ibcForeignPacket(2, b.addr("bob").String(), 500)
		recvs := []soloRecv{
			{from: "sm-badsig", height: clienttypes.NewHeight(0, soloSequence), sequence: soloSequence, key: soloOtherKey(), timestamp: ibcSoloTimestamp},
			{from: "sm-stale", height: clienttypes.NewHeight(0, soloSequence-1), sequence: soloSequence - 1, key: ibcSoloKey(), timestamp: ibcSoloTimestamp},
			{from: "sm-revision", height: clienttypes.NewHeight(1, soloSequence), sequence: soloSequence, key: ibcSoloKey(), timestamp: ibcSoloTimestamp},
			{from: "sm-early", height: clienttypes.NewHeight(0, soloSequence), sequence: soloSequence, key: ibcSoloKey(), timestamp: ibcSoloTimestamp - 1},
			{from: "sm-garbage", height: clienttypes.NewHeight(0, soloSequence), proof: []byte{0xff}},
			{from: "sm-multidata", height: clienttypes.NewHeight(0, soloSequence), sequence: soloSequence, key: ibcSoloKey(), timestamp: ibcSoloTimestamp, multi: true},
		}
		noSig, err := cdc.Marshal(&solomachine.TimestampedSignatureData{Timestamp: ibcSoloTimestamp})
		if err != nil {
			return err
		}
		recvs = append(recvs, soloRecv{from: "sm-nosig", height: clienttypes.NewHeight(0, soloSequence), proof: noSig})
		for _, r := range recvs {
			proof := r.proof
			if proof == nil {
				if proof, err = soloPacketProof(cdc, packet, r.sequence, r.key, r.timestamp, r.multi); err != nil {
					return err
				}
			}
			if err := b.msg(channeltypes.NewMsgRecvPacket(packet, proof, r.height, b.addr(r.from).String()), big...); err != nil {
				return err
			}
		}
		solo := ibcSoloKey().PubKey()
		if err := soloCreate(b, "sm-seq0", 0, solo, ibcSoloDiversifier, ibcSoloTimestamp); err != nil {
			return err
		}
		// A solo machine client state with a 07-tendermint consensus state.
		pk, err := codectypes.NewAnyWithValue(solo)
		if err != nil {
			return err
		}
		smCons := &solomachine.ConsensusState{PublicKey: pk, Diversifier: ibcSoloDiversifier, Timestamp: ibcSoloTimestamp}
		mismatch, err := clienttypes.NewMsgCreateClient(solomachine.NewClientState(1, smCons, false),
			ibctm.NewConsensusState(time.Unix(int64(ibcSoloTimestamp), 0).UTC(), commitmenttypes.NewMerkleRoot([]byte("root")), make([]byte, 32)), b.addr("sm-mismatch").String())
		if err != nil {
			return err
		}
		if err := b.msg(mismatch, big...); err != nil {
			return err
		}
		if err := soloCreate(b, "sm-blank", 1, solo, "  ", ibcSoloTimestamp); err != nil {
			return err
		}
		if err := soloCreate(b, "sm-ts0", 1, solo, ibcSoloDiversifier, 0); err != nil {
			return err
		}
		multi := kmultisig.NewLegacyAminoPubKey(2, []cryptotypes.PubKey{ibcSoloKey().PubKey(), soloOtherKey().PubKey()})
		if err := soloCreate(b, "sm-multikey", 1, multi, ibcSoloDiversifier, ibcSoloTimestamp); err != nil {
			return err
		}
		ed := sdked25519.GenPrivKeyFromSecret([]byte("celestia-rs synthetic ed25519 solo machine")).PubKey()
		if err := soloCreate(b, "sm-edkey", 1, ed, ibcSoloDiversifier, ibcSoloTimestamp); err != nil {
			return err
		}
		return b.msg(connectiontypes.NewMsgConnectionOpenInit(ibcSoloHostClient, ibcSoloClient,
			commitmenttypes.NewMerklePrefix([]byte("ibc")), nil, 0, b.addr("bob").String()), big...)
	case b.height == 11:
		return soloBadAck(b, cdc)
	case b.height == 12:
		packet := ibcForeignPacket(2, b.addr("bob").String(), 500)
		proof, err := soloPacketProof(cdc, packet, soloSequence, ibcSoloKey(), ibcSoloTimestamp, false)
		if err != nil {
			return err
		}
		return b.msg(channeltypes.NewMsgRecvPacket(packet, proof, clienttypes.NewHeight(0, soloSequence), b.addr("carol").String()), big...)
	default:
		return soloClientTxs(b)
	}
}

// soloBadAck is sm-ack's ConnectionOpenAck of connection-1: a valid
// connection proof at sequence 6 and a client state proof at 7 signed by
// another key.
func soloBadAck(b *txBuilder, cdc sdkcodec.BinaryCodec) error {
	const counterpartyConn = "connection-on-solomachine-1"
	version := connectiontypes.ExportedVersionsToProto(connectiontypes.GetCompatibleVersions())[0]
	counterparty := connectiontypes.NewCounterparty(ibcSoloHostClient, "connection-1", commitmenttypes.NewMerklePrefix([]byte("ibc")))
	end := connectiontypes.NewConnectionEnd(connectiontypes.TRYOPEN, ibcSoloClient, counterparty, []*connectiontypes.Version{version}, 0)
	connPath, err := ibcPrefixed(host.ConnectionPath(counterpartyConn))
	if err != nil {
		return err
	}
	connBz, err := solomachine.ConnectionStateSignBytes(cdc, soloSequence, ibcSoloTimestamp, ibcSoloDiversifier, connPath, end)
	if err != nil {
		return err
	}
	proofTry, err := soloProof(cdc, ibcSoloKey(), connBz, ibcSoloTimestamp, false)
	if err != nil {
		return err
	}
	self := ibcSelfClientState()
	clientPath, err := ibcPrefixed(host.FullClientStatePath(ibcSoloClient))
	if err != nil {
		return err
	}
	clientBz, err := solomachine.ClientStateSignBytes(cdc, soloSequence+1, ibcSoloTimestamp, ibcSoloDiversifier, clientPath, self)
	if err != nil {
		return err
	}
	proofClient, err := soloProof(cdc, soloOtherKey(), clientBz, ibcSoloTimestamp, false)
	if err != nil {
		return err
	}
	return b.msg(connectiontypes.NewMsgConnectionOpenAck("connection-1", counterpartyConn, self, proofTry, proofClient, proofClient,
		clienttypes.NewHeight(0, soloSequence), clienttypes.NewHeight(0, ibcConsensusHeight), version, b.addr("sm-ack").String()), big...)
}

// soloRecv is a failing MsgRecvPacket of packet 2: its proof (when not
// given) signs the commitment at sequence by key at timestamp.
type soloRecv struct {
	from      string
	height    clienttypes.Height
	sequence  uint64
	key       cryptotypes.PrivKey
	timestamp uint64
	multi     bool
	proof     []byte
}
