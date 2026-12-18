package main

// X25519 and Merlin vectors for the secret connection handshake, answered
// by the code celestia-core v0.42.8's p2p/conn/secret_connection.go calls:
// golang.org/x/crypto/curve25519.X25519 (the DH secret, refused when all
// zeros) and curve25519-voi's primitives/merlin (the transcript that binds
// the handshake and gives the challenge each side signs).
//
// X25519 inputs aim at the edges: every low-order u (with and without bit
// 255 set), u at and above p = 2^255 - 19, scalars whose clamping matters,
// the RFC 7748 vectors, and pseudo-random scalars and points. Merlin
// inputs are transcripts whose labels, messages and challenges end on
// both sides of every STROBE block boundary (166 bytes), including empty
// ones.
//
// UPDATE_X25519_MERLIN_VECTORS=1 go test -run TestX25519MerlinVectors
// regenerates the fixtures; ordinary runs reproduce them against the
// pinned Go release.

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"math/big"
	"os"
	"testing"

	"github.com/oasisprotocol/curve25519-voi/primitives/merlin"
	"golang.org/x/crypto/curve25519"
)

type x25519Case struct {
	Label  string `json:"label"`
	Scalar string `json:"scalar"`
	U      string `json:"u"`
	// Shared is X25519(scalar, u), empty when Go refuses it.
	Shared string `json:"shared"`
	Err    string `json:"err"`
}

type x25519Vectors struct {
	Source string       `json:"source"`
	Cases  []x25519Case `json:"cases"`
}

type merlinOp struct {
	// Op is "append" (AppendMessage(label, data)) or "challenge"
	// (ExtractBytes of len bytes, answered in out).
	Op    string `json:"op"`
	Label string `json:"label"`
	Data  string `json:"data,omitempty"`
	Len   int    `json:"len,omitempty"`
	Out   string `json:"out,omitempty"`
}

type merlinTranscript struct {
	Name     string     `json:"name"`
	AppLabel string     `json:"app_label"`
	Ops      []merlinOp `json:"ops"`
}

type merlinVectors struct {
	Source      string             `json:"source"`
	Transcripts []merlinTranscript `json:"transcripts"`
}

// le32 encodes a non-negative big integer as 32 little-endian bytes (the
// low 256 bits).
func le32(n *big.Int) []byte {
	be := new(big.Int).And(n, new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1))).Bytes()
	out := make([]byte, 32)
	for i, b := range be {
		out[len(be)-1-i] = b
	}
	return out
}

func x25519Fixture(t *testing.T) x25519Vectors {
	rng := &ed25519Rand{label: "x25519"}
	v := x25519Vectors{Source: "golang.org/x/crypto v0.57.0 curve25519.X25519 (celestia-core v0.42.8 p2p/conn)"}
	add := func(label string, scalar, u []byte) {
		c := x25519Case{Label: label, Scalar: hex.EncodeToString(scalar), U: hex.EncodeToString(u)}
		out, err := curve25519.X25519(scalar, u)
		if err != nil {
			c.Err = err.Error()
		} else {
			c.Shared = hex.EncodeToString(out)
		}
		v.Cases = append(v.Cases, c)
	}
	mustHex := func(s string) []byte {
		b, err := hex.DecodeString(s)
		if err != nil {
			t.Fatal(err)
		}
		return b
	}

	// RFC 7748 section 5.2.
	add("rfc7748 5.2 #1",
		mustHex("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4"),
		mustHex("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c"))
	add("rfc7748 5.2 #2",
		mustHex("4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d"),
		mustHex("e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493"))
	// RFC 7748 section 6.1.
	alice := mustHex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")
	bob := mustHex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb")
	alicePub := mustHex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
	bobPub := mustHex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")
	add("rfc7748 6.1 alice public", alice, curve25519.Basepoint)
	add("rfc7748 6.1 bob public", bob, curve25519.Basepoint)
	add("rfc7748 6.1 alice shared", alice, bobPub)
	add("rfc7748 6.1 bob shared", bob, alicePub)

	p := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 255), big.NewInt(19))
	two255 := new(big.Int).Lsh(big.NewInt(1), 255)
	lowOrder := []*big.Int{
		big.NewInt(0),
		big.NewInt(1),
		// Points of order 8.
		mustBig(t, "325606250916557431795983626356110631294008115727848805560023387167927233504"),
		mustBig(t, "39382357235489614581723060781553021112529911719440698176882885853963445705823"),
		// p - 1 (order 2), p and p + 1 (0 and 1 again).
		new(big.Int).Sub(p, big.NewInt(1)),
		new(big.Int).Set(p),
		new(big.Int).Add(p, big.NewInt(1)),
	}
	scalars := [][]byte{rng.bytes(32), rng.bytes(32)}
	for _, u := range lowOrder {
		for _, s := range scalars {
			add("low-order u", s, le32(u))
			add("low-order u, bit 255 set", s, le32(new(big.Int).Add(u, two255)))
		}
	}
	// Non-canonical u: p + i for every i with p + i < 2^255, then the same
	// with bit 255 set, and 2^256 - 1.
	for i := int64(0); i < 19; i++ {
		u := new(big.Int).Add(p, big.NewInt(i))
		add("u >= p", scalars[0], le32(u))
		add("u >= p, bit 255 set", scalars[0], le32(new(big.Int).Add(u, two255)))
	}
	add("u = 2^256 - 1", scalars[0], bytes.Repeat([]byte{0xff}, 32))
	// Scalars whose clamping matters.
	zero := make([]byte, 32)
	ones := bytes.Repeat([]byte{0xff}, 32)
	for _, s := range [][]byte{zero, ones, append([]byte{7}, zero[1:]...)} {
		add("clamped scalar, base point", s, curve25519.Basepoint)
		add("clamped scalar, random u", s, rng.bytes(32))
	}
	// Random u and random public keys (bit 255 set on half of each).
	for i := 0; i < 64; i++ {
		s := rng.bytes(32)
		u := rng.bytes(32)
		if i%2 == 1 {
			u[31] |= 0x80
		}
		add("random u", s, u)
		pub, err := curve25519.X25519(rng.bytes(32), curve25519.Basepoint)
		if err != nil {
			t.Fatal(err)
		}
		if i%2 == 1 {
			pub[31] |= 0x80
		}
		add("random public key", s, pub)
	}
	// Wrong lengths: Go refuses them; the Rust side takes [u8; 32] and the
	// fuzz-diff op answers the same error text.
	add("short scalar", zero[:31], curve25519.Basepoint)
	add("long point", scalars[0], append(append([]byte{}, curve25519.Basepoint...), 0))
	return v
}

func mustBig(t *testing.T, s string) *big.Int {
	n, ok := new(big.Int).SetString(s, 10)
	if !ok {
		t.Fatalf("bad integer %q", s)
	}
	return n
}

func merlinFixture() merlinVectors {
	rng := &ed25519Rand{label: "merlin"}
	v := merlinVectors{Source: "github.com/oasisprotocol/curve25519-voi v0.0.0-20230904125328-1f23a7beb09a primitives/merlin (celestia-core v0.42.8 p2p/conn)"}
	run := func(name, appLabel string, ops []merlinOp) {
		tr := merlin.NewTranscript(appLabel)
		for i := range ops {
			switch ops[i].Op {
			case "append":
				data, _ := hex.DecodeString(ops[i].Data) // Written by this file.
				tr.AppendMessage(ops[i].Label, data)
			case "challenge":
				out := make([]byte, ops[i].Len)
				tr.ExtractBytes(out, ops[i].Label)
				ops[i].Out = hex.EncodeToString(out)
			}
		}
		v.Transcripts = append(v.Transcripts, merlinTranscript{Name: name, AppLabel: appLabel, Ops: ops})
	}
	// Labels are printable so that they survive JSON as written.
	text := func(n int) string {
		b := rng.bytes(n)
		for i := range b {
			b[i] = 'a' + b[i]%26
		}
		return string(b)
	}
	appendOp := func(label string, data []byte) merlinOp {
		return merlinOp{Op: "append", Label: label, Data: hex.EncodeToString(data)}
	}
	challenge := func(label string, n int) merlinOp {
		return merlinOp{Op: "challenge", Label: label, Len: n}
	}

	// merlin's equivalence_simple.
	run("simple", "test protocol", []merlinOp{
		appendOp("some label", []byte("some data")),
		challenge("challenge", 32),
	})
	// The secret connection's handshake, with random ephemeral keys and DH
	// secret.
	for i := 0; i < 4; i++ {
		run("secret connection", "TENDERMINT_SECRET_CONNECTION_TRANSCRIPT_HASH", []merlinOp{
			appendOp("EPHEMERAL_LOWER_PUBLIC_KEY", rng.bytes(32)),
			appendOp("EPHEMERAL_UPPER_PUBLIC_KEY", rng.bytes(32)),
			appendOp("DH_SECRET", rng.bytes(32)),
			challenge("SECRET_CONNECTION_MAC", 32),
		})
	}
	// Lengths on both sides of one and two STROBE blocks (rate 166).
	edges := []int{0, 1, 2, 31, 32, 33, 159, 160, 161, 162, 163, 164, 165, 166, 167, 168, 331, 332, 333, 500}
	for _, n := range edges {
		run("message length edge", "edges", []merlinOp{
			appendOp("m", rng.bytes(n)),
			challenge("c", 32),
		})
		run("challenge length edge", "edges", []merlinOp{
			appendOp("m", []byte("x")),
			challenge("c", n),
			challenge("again", 7),
		})
		run("label length edge", text(n%200), []merlinOp{
			appendOp(string(bytes.Repeat([]byte{'l'}, n)), nil),
			challenge(string(bytes.Repeat([]byte{'c'}, n)), 16),
		})
	}
	// Pseudo-random transcripts: up to 12 operations each.
	for i := 0; i < 48; i++ {
		var ops []merlinOp
		count := int(rng.bytes(1)[0]%12) + 1
		for j := 0; j < count; j++ {
			b := rng.bytes(3)
			label := text(int(b[1] % 40))
			n := int(b[2]) + int(b[0]&1)*int(b[2])
			if b[0]%3 == 0 {
				ops = append(ops, challenge(label, n))
			} else {
				ops = append(ops, appendOp(label, rng.bytes(n)))
			}
		}
		run("random", text(int(rng.bytes(1)[0]%24)), ops)
	}
	return v
}

func writeVectors(t *testing.T, path string, v any) {
	t.Helper()
	data, err := json.MarshalIndent(v, "", " ")
	if err != nil {
		t.Fatal(err)
	}
	data = append(data, '\n')
	if os.Getenv("UPDATE_X25519_MERLIN_VECTORS") == "1" {
		if err := os.WriteFile(path, data, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	want, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(want, data) {
		t.Fatalf("%s is stale: run UPDATE_X25519_MERLIN_VECTORS=1 go test -run TestX25519MerlinVectors", path)
	}
}

func TestX25519MerlinVectors(t *testing.T) {
	writeVectors(t, "../../fixtures/crypto/x25519.json", x25519Fixture(t))
	writeVectors(t, "../../fixtures/crypto/merlin.json", merlinFixture())
}
