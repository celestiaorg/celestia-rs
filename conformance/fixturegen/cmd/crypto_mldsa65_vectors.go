package cmd

import (
	"encoding/hex"
	"flag"
	"fmt"

	"github.com/cloudflare/circl/sign/mldsa/mldsa65"
)

// The CometBFT v0.40 / v0.38.26 `crypto/mldsa65` package wraps circl and
// signs deterministically over an empty context ("pure" ML-DSA). These
// vectors call circl the same way, so they pin that wire behavior without
// importing a CometBFT version that the rest of fixturegen does not use.

func init() {
	All = append(All, Subcommand{
		Name:        "crypto-mldsa65",
		Description: "Emit CometBFT ML-DSA-65 (circl, empty context) vectors for the crypto crate.",
		Run:         runCryptoMlDsa65,
	})
}

type cryptoMlDsa65Fixture struct {
	Scenario string              `json:"scenario"`
	Cases    []cryptoMlDsa65Case `json:"cases"`
}

type cryptoMlDsa65Case struct {
	Label        string `json:"label"`
	SeedHex      string `json:"seed_hex"`
	PublicKeyHex string `json:"public_key_hex"`
	MessageHex   string `json:"message_hex"`
	SignatureHex string `json:"signature_hex"`
	AddressHex   string `json:"address_hex"`
}

func runCryptoMlDsa65(args []string) error {
	fs := flag.NewFlagSet("crypto-mldsa65", flag.ContinueOnError)
	out := fs.String("out", "conformance/fixtures/crypto/mldsa65.json", "Output file path.")
	if err := fs.Parse(args); err != nil {
		return err
	}

	inputs := []struct {
		label string
		seed  []byte
		msg   []byte
	}{
		{"empty-message", sha256Bytes([]byte("celestia mldsa65 empty")), []byte{}},
		{"vote-sign-bytes", sha256Bytes([]byte("celestia mldsa65 validator")), []byte("vote sign bytes")},
		{"binary-message", sha256Bytes([]byte("celestia mldsa65 binary")), allBytes256()},
	}

	cases := make([]cryptoMlDsa65Case, 0, len(inputs))
	for _, in := range inputs {
		var seed [mldsa65.SeedSize]byte
		copy(seed[:], in.seed)
		pk, sk := mldsa65.NewKeyFromSeed(&seed)
		sig := make([]byte, mldsa65.SignatureSize)
		if err := mldsa65.SignTo(sk, in.msg, nil, false, sig); err != nil {
			return fmt.Errorf("sign mldsa65 %s: %w", in.label, err)
		}
		pkBytes, err := pk.MarshalBinary()
		if err != nil {
			return fmt.Errorf("marshal mldsa65 pubkey %s: %w", in.label, err)
		}
		if !mldsa65.Verify(pk, in.msg, nil, sig) {
			return fmt.Errorf("mldsa65 %s: self-verify failed", in.label)
		}
		cases = append(cases, cryptoMlDsa65Case{
			Label:        in.label,
			SeedHex:      hex.EncodeToString(in.seed),
			PublicKeyHex: hex.EncodeToString(pkBytes),
			MessageHex:   hex.EncodeToString(in.msg),
			SignatureHex: hex.EncodeToString(sig),
			AddressHex:   hex.EncodeToString(sha256Bytes(pkBytes)[:20]),
		})
	}

	fixture := cryptoMlDsa65Fixture{Scenario: "crypto-mldsa65", Cases: cases}
	if err := writeJSON(*out, fixture); err != nil {
		return fmt.Errorf("emit crypto-mldsa65: %w", err)
	}
	fmt.Printf("wrote %s\n", *out)
	return nil
}
