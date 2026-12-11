package main

// ZIP-215 Ed25519 vectors, answered by celestia-core v0.42.8's own
// crypto/ed25519 (curve25519-voi with VerifyOptionsZIP_215): single
// verification, batch verification and authority-key admission, plus Go's
// standard crypto/ed25519.Verify for the same inputs.
//
// The inputs aim at the edges where Ed25519 verifiers disagree: every
// encoding of the eight small-order points (canonical, y >= p, and the
// sign bit set on x = 0), mixed-order public keys and R values, scalars
// S >= L, points off the curve, and ordinary signatures with corrupted
// bytes. Batches mix them so that batch and single verification are
// compared on the same items.
//
// UPDATE_ED25519_VECTORS=1 go test -run TestEd25519Vectors regenerates the
// fixture; ordinary runs reproduce it against the pinned Go release.

import (
	"bytes"
	stded25519 "crypto/ed25519"
	"crypto/sha256"
	"crypto/sha512"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"math/big"
	"os"
	"testing"

	"filippo.io/edwards25519"
	"github.com/cometbft/cometbft/crypto/ed25519"
)

type ed25519Single struct {
	Label     string `json:"label"`
	PublicKey string `json:"public_key"`
	Message   string `json:"message"`
	Signature string `json:"signature"`
	Ok        bool   `json:"ok"`
	// StdOk is Go's crypto/ed25519.Verify (RFC 8032, cofactorless), which
	// x/fibre uses for validator signatures before app v12.
	StdOk bool `json:"std_ok"`
}

type ed25519Batch struct {
	Items []int  `json:"items"`
	Ok    bool   `json:"ok"`
	Valid []bool `json:"valid"`
}

type ed25519Authority struct {
	PublicKey string `json:"public_key"`
	Err       string `json:"err"`
}

type ed25519Vectors struct {
	Source    string             `json:"source"`
	Single    []ed25519Single    `json:"single"`
	Batches   []ed25519Batch     `json:"batches"`
	Authority []ed25519Authority `json:"authority"`
}

// ed25519Rand is a deterministic byte stream: SHA-256 of a label and counter.
type ed25519Rand struct {
	label string
	n     uint64
}

func (r *ed25519Rand) bytes(n int) []byte {
	var out []byte
	for len(out) < n {
		var ctr [8]byte
		binary.BigEndian.PutUint64(ctr[:], r.n)
		r.n++
		h := sha256.Sum256(append([]byte(r.label), ctr[:]...))
		out = append(out, h[:]...)
	}
	return out[:n]
}

func (r *ed25519Rand) intn(n int) int {
	return int(binary.BigEndian.Uint64(r.bytes(8)) % uint64(n))
}

// ed25519SmallOrderEncodings returns every 32-byte encoding of a
// small-order point: the canonical encodings of the eight torsion points,
// the same y values plus p where that still fits in 255 bits, and each of
// those with the sign bit flipped.
func ed25519SmallOrderEncodings(t *testing.T) [][]byte {
	t.Helper()
	// A point of order 8 (curve25519-dalek's EIGHT_TORSION[1]).
	gen, _ := hex.DecodeString("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a")
	t8, err := new(edwards25519.Point).SetBytes(gen)
	if err != nil {
		t.Fatal(err)
	}
	p := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 255), big.NewInt(19))
	seen := map[string]bool{}
	var out [][]byte
	add := func(b []byte) {
		if !seen[string(b)] {
			seen[string(b)] = true
			out = append(out, b)
		}
	}
	acc := edwards25519.NewIdentityPoint()
	for k := 0; k < 8; k++ {
		canonical := acc.Bytes()
		sign := canonical[31] & 0x80
		yLE := append([]byte(nil), canonical...)
		yLE[31] &= 0x7f
		y := new(big.Int).SetBytes(reverse(yLE))
		variants := [][]byte{canonical}
		if yp := new(big.Int).Add(y, p); yp.BitLen() <= 255 {
			enc := reverse(leftPad(yp.Bytes(), 32))
			enc[31] |= sign
			variants = append(variants, enc)
		}
		for _, v := range variants {
			add(v)
			flipped := append([]byte(nil), v...)
			flipped[31] ^= 0x80
			add(flipped)
		}
		acc = new(edwards25519.Point).Add(acc, t8)
	}
	if !bytes.Equal(acc.Bytes(), edwards25519.NewIdentityPoint().Bytes()) {
		t.Fatal("generator is not of order 8")
	}
	return out
}

func reverse(b []byte) []byte {
	out := make([]byte, len(b))
	for i := range b {
		out[len(b)-1-i] = b[i]
	}
	return out
}

func leftPad(b []byte, n int) []byte {
	return append(make([]byte, n-len(b)), b...)
}

// ed25519Challenge is k = SHA-512(R || A || M) mod L.
func ed25519Challenge(t *testing.T, r, a, msg []byte) *edwards25519.Scalar {
	t.Helper()
	h := sha512.New()
	h.Write(r)
	h.Write(a)
	h.Write(msg)
	k, err := new(edwards25519.Scalar).SetUniformBytes(h.Sum(nil))
	if err != nil {
		t.Fatal(err)
	}
	return k
}

func TestEd25519Vectors(t *testing.T) {
	rng := &ed25519Rand{label: "celestia-rs ed25519 zip215 vectors"}
	small := ed25519SmallOrderEncodings(t)
	gen, _ := hex.DecodeString("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a")
	t8, _ := new(edwards25519.Point).SetBytes(gen)
	torsion := func(k int) *edwards25519.Point {
		acc := edwards25519.NewIdentityPoint()
		for i := 0; i < k; i++ {
			acc = new(edwards25519.Point).Add(acc, t8)
		}
		return acc
	}
	// L as a little-endian integer, for S + L.
	l := new(big.Int)
	l.SetString("7237005577332262213973186563042994240857116359379907606001950938285454250989", 10)

	var v ed25519Vectors
	v.Source = "github.com/celestiaorg/celestia-core v0.42.8 crypto/ed25519"
	addCase := func(label string, pk, msg, sig []byte) {
		v.Single = append(v.Single, ed25519Single{
			Label:     label,
			PublicKey: hex.EncodeToString(pk),
			Message:   hex.EncodeToString(msg),
			Signature: hex.EncodeToString(sig),
			Ok:        ed25519.PubKey(pk).VerifySignature(msg, sig),
			StdOk:     stded25519.Verify(stded25519.PublicKey(pk), msg, sig),
		})
	}
	type key struct {
		a  *edwards25519.Scalar
		pk []byte
	}
	newKey := func() key {
		seed := rng.bytes(32)
		h := sha512.Sum512(seed)
		a, err := new(edwards25519.Scalar).SetBytesWithClamping(h[:32])
		if err != nil {
			t.Fatal(err)
		}
		return key{a, new(edwards25519.Point).ScalarBaseMult(a).Bytes()}
	}
	nonce := func() *edwards25519.Scalar {
		r, err := new(edwards25519.Scalar).SetUniformBytes(rng.bytes(64))
		if err != nil {
			t.Fatal(err)
		}
		return r
	}
	// sign returns R || S for public-key encoding pk, with R = rB + torsion.
	sign := func(k key, pk []byte, rTorsion int, msg []byte) []byte {
		r := nonce()
		rPoint := new(edwards25519.Point).ScalarBaseMult(r)
		rPoint.Add(rPoint, torsion(rTorsion))
		rEnc := rPoint.Bytes()
		s := new(edwards25519.Scalar).MultiplyAdd(ed25519Challenge(t, rEnc, pk, msg), k.a, r)
		return append(rEnc, s.Bytes()...)
	}
	msg := []byte("Zcash")

	// 1. Small-order A and R in every encoding, S = 0.
	zero := make([]byte, 32)
	for _, a := range small {
		for _, r := range small {
			addCase("small-order A and R, S = 0", a, msg, append(append([]byte(nil), r...), zero...))
		}
	}
	// 2. Real A, small-order R in every encoding, S = k*a.
	for _, r := range small {
		k := newKey()
		s := new(edwards25519.Scalar).Multiply(ed25519Challenge(t, r, k.pk, msg), k.a)
		addCase("small-order R, real A", k.pk, msg, append(append([]byte(nil), r...), s.Bytes()...))
	}
	// 3. Small-order A in every encoding, real R, S = r.
	for _, a := range small {
		r := nonce()
		rEnc := new(edwards25519.Point).ScalarBaseMult(r).Bytes()
		addCase("small-order A, real R", a, msg, append(rEnc, r.Bytes()...))
	}
	// 4. Mixed-order A and R: torsion added to one, both or neither.
	for i := 0; i < 64; i++ {
		k := newKey()
		ta, tr := rng.intn(8), rng.intn(8)
		switch i % 4 {
		case 0:
			ta, tr = 0, 0
		case 1:
			tr = 0
		case 2:
			ta = 0
		}
		aPoint, err := new(edwards25519.Point).SetBytes(k.pk)
		if err != nil {
			t.Fatal(err)
		}
		pk := new(edwards25519.Point).Add(aPoint, torsion(ta)).Bytes()
		m := rng.bytes(rng.intn(48))
		addCase("mixed-order A and R", pk, m, sign(k, pk, tr, m))
	}
	// 5. Non-canonical S: S + L and S with high bits set.
	for i := 0; i < 32; i++ {
		k := newKey()
		m := rng.bytes(16)
		sig := sign(k, k.pk, 0, m)
		s := new(big.Int).SetBytes(reverse(sig[32:]))
		bumped := append([]byte(nil), sig...)
		switch i % 3 {
		case 0:
			copy(bumped[32:], reverse(leftPad(new(big.Int).Add(s, l).Bytes(), 32)))
		case 1:
			bumped[63] |= 0x80
		default:
			bumped[63] |= 0x10
		}
		addCase("non-canonical S", k.pk, m, bumped)
	}
	// 6. Ordinary signatures, then the same with one flipped bit.
	for i := 0; i < 64; i++ {
		priv := ed25519.GenPrivKeyFromSecret(rng.bytes(32))
		pk := priv.PubKey().Bytes()
		m := rng.bytes(rng.intn(64))
		sig, err := priv.Sign(m)
		if err != nil {
			t.Fatal(err)
		}
		addCase("valid", pk, m, sig)
		bit := rng.intn(8 * (32 + 64 + len(m) + 1))
		pk2, sig2, m2 := append([]byte(nil), pk...), append([]byte(nil), sig...), append([]byte(nil), m...)
		switch {
		case bit < 256:
			pk2[bit/8] ^= 1 << (bit % 8)
		case bit < 256+512:
			sig2[(bit-256)/8] ^= 1 << (bit % 8)
		case len(m2) > 0:
			m2[(bit-768)/8%len(m2)] ^= 1 << (bit % 8)
		default:
			m2 = []byte{0}
		}
		addCase("one flipped bit", pk2, m2, sig2)
	}
	// 7. Random bytes, and keys whose y has no point (off the curve).
	for i := 0; i < 32; i++ {
		addCase("random", rng.bytes(32), rng.bytes(8), rng.bytes(64))
	}
	for i := 0; i < 16; i++ {
		k := newKey()
		pk := append([]byte(nil), k.pk...)
		for {
			pk[0]++
			if _, err := new(edwards25519.Point).SetBytes(pk); err != nil {
				break
			}
		}
		m := rng.bytes(8)
		addCase("public key off the curve", pk, m, sign(k, k.pk, 0, m))
	}

	// Batches over the single cases: random mixes, all-valid sets with
	// small-order and mixed-order items, and the empty batch.
	addBatch := func(items []int) {
		bv := ed25519.NewBatchVerifier()
		for _, i := range items {
			c := v.Single[i]
			pk, _ := hex.DecodeString(c.PublicKey)
			m, _ := hex.DecodeString(c.Message)
			s, _ := hex.DecodeString(c.Signature)
			if err := bv.Add(ed25519.PubKey(pk), m, s); err != nil {
				t.Fatal(err)
			}
		}
		ok, valid := bv.Verify()
		v.Batches = append(v.Batches, ed25519Batch{Items: items, Ok: ok, Valid: valid})
	}
	addBatch([]int{})
	var okItems []int
	for i, c := range v.Single {
		if c.Ok {
			okItems = append(okItems, i)
		}
	}
	for b := 0; b < 128; b++ {
		n := 1 + rng.intn(8)
		items := make([]int, n)
		for j := range items {
			if b%2 == 0 {
				items[j] = okItems[rng.intn(len(okItems))]
			} else {
				items[j] = rng.intn(len(v.Single))
			}
		}
		addBatch(items)
	}
	for i := range v.Single {
		addBatch([]int{i})
	}

	// Authority-key admission for every distinct public key.
	seen := map[string]bool{}
	for _, c := range v.Single {
		if seen[c.PublicKey] {
			continue
		}
		seen[c.PublicKey] = true
		pk, _ := hex.DecodeString(c.PublicKey)
		e := ""
		if err := ed25519.PubKey(pk).ValidateAuthorityKey(); err != nil {
			e = err.Error()
		}
		v.Authority = append(v.Authority, ed25519Authority{PublicKey: c.PublicKey, Err: e})
	}

	data, err := json.MarshalIndent(v, "", " ")
	if err != nil {
		t.Fatal(err)
	}
	data = append(data, '\n')
	path := "../../fixtures/crypto/ed25519-zip215.json"
	if os.Getenv("UPDATE_ED25519_VECTORS") == "1" {
		if err := os.WriteFile(path, data, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	want, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(want, data) {
		t.Fatalf("%s is stale: run UPDATE_ED25519_VECTORS=1 go test -run TestEd25519Vectors", path)
	}
}
