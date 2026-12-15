package cmd

import (
	"fmt"

	"github.com/cosmos/cosmos-sdk/codec/types"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	txtypes "github.com/cosmos/cosmos-sdk/types/tx"
	signing "github.com/cosmos/cosmos-sdk/types/tx/signing"
)

// Cosmos SDK constants and fixtures shared by the ante vector generators.
// The key seed keeps its original name so the committed ante fixtures stay
// byte for byte the same.
const (
	cosmosAccountPrefix      = "celestia"
	cosmosSecp256k1TypeURL   = "/cosmos.crypto.secp256k1.PubKey"
	cosmosOpaqueMsgTypeURL   = "/cosmos.bank.v1beta1.MsgSend"
	cosmosExtensionTypeURL   = "/celestia.tx.v1.Extension"
	cosmosNonCriticalTypeURL = "/celestia.tx.v1.NonCriticalExtension"
)

func cosmosPublicKey() *secp256k1.PubKey {
	return secp256k1.GenPrivKeyFromSecret([]byte("cosmos-types-conformance")).PubKey().(*secp256k1.PubKey)
}

func cosmosPublicKeyAny() *types.Any {
	any, err := types.NewAnyWithValue(cosmosPublicKey())
	if err != nil {
		panic(fmt.Sprintf("pack public key any: %v", err))
	}
	return any
}

func cosmosSingleModeInfo() *txtypes.ModeInfo {
	return &txtypes.ModeInfo{
		Sum: &txtypes.ModeInfo_Single_{
			Single: &txtypes.ModeInfo_Single{Mode: signing.SignMode_SIGN_MODE_DIRECT},
		},
	}
}
