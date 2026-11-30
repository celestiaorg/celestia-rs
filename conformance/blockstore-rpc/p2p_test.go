package main

import (
	"net"
	"path/filepath"
	"sync"
	"testing"
	"time"

	"github.com/cometbft/cometbft/libs/log"
	"github.com/cometbft/cometbft/p2p"
	bcproto "github.com/cometbft/cometbft/proto/tendermint/blocksync"
	protomem "github.com/cometbft/cometbft/proto/tendermint/mempool"
	propproto "github.com/cometbft/cometbft/proto/tendermint/propagation"
	"github.com/cometbft/cometbft/store"
	"github.com/cometbft/cometbft/types"
	"github.com/cosmos/gogoproto/proto"

	dbm "github.com/cometbft/cometbft-db"
)

const testChain = "blockstore-p2p-test"

// recorder is the block sync client of the test: it keeps what the server sends.
type recorder struct {
	p2p.BaseReactor
	got chan proto.Message
}

func newRecorder() *recorder {
	r := &recorder{got: make(chan proto.Message, 64)}
	r.BaseReactor = *p2p.NewBaseReactor("BlockSync", r)
	return r
}

func (*recorder) GetChannels() []*p2p.ChannelDescriptor { return blocksyncChannels() }
func (r *recorder) Receive(e p2p.Envelope)              { r.got <- e.Message }

func (r *recorder) next(t *testing.T) proto.Message {
	t.Helper()
	select {
	case m := <-r.got:
		return m
	case <-time.After(10 * time.Second):
		t.Fatal("no message from the server")
		return nil
	}
}

// fillStore saves blocks 1..n; the last tx of each block spans several parts.
func fillStore(t *testing.T, n int64) *store.BlockStore {
	t.Helper()
	bs := store.NewBlockStore(dbm.NewMemDB())
	commit := func(h int64) *types.Commit {
		id := types.BlockID{Hash: make([]byte, 32), PartSetHeader: types.PartSetHeader{Total: 1, Hash: make([]byte, 32)}}
		return &types.Commit{Height: h, BlockID: id, Signatures: []types.CommitSig{{
			BlockIDFlag:      types.BlockIDFlagCommit,
			ValidatorAddress: make([]byte, 20),
			Timestamp:        time.Unix(h, 0).UTC(),
			Signature:        make([]byte, 64),
		}}}
	}
	for h := int64(1); h <= n; h++ {
		txs := []types.Tx{{byte(h)}, make([]byte, 3*types.BlockPartSizeBytes)}
		block := types.MakeBlock(h, types.Data{Txs: txs}, commit(h-1), nil)
		block.ProposerAddress = make([]byte, 20)
		parts, err := block.MakePartSet(types.BlockPartSizeBytes)
		if err != nil {
			t.Fatal(err)
		}
		bs.SaveBlock(block, parts, commit(h))
	}
	return bs
}

func startSwitch(t *testing.T, r p2p.Reactor) *p2p.Switch {
	t.Helper()
	key, err := p2p.LoadOrGenNodeKey(filepath.Join(t.TempDir(), "node_key.json"))
	if err != nil {
		t.Fatal(err)
	}
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	laddr := "tcp://" + l.Addr().String()
	l.Close()
	sw, err := newSwitch(testChain, laddr, key, r, log.NewNopLogger())
	if err != nil {
		t.Fatal(err)
	}
	if err := sw.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = sw.Stop() })
	return sw
}

func TestServesStatusAndStoredBlocks(t *testing.T) {
	const height = 4
	bs := fillStore(t, height)
	server := startSwitch(t, newServeReactor(bs))
	client := newRecorder()
	clientSw := startSwitch(t, client)
	if err := clientSw.DialPeerWithAddress(server.NetAddress()); err != nil {
		t.Fatal(err)
	}

	// The server announces its range when the peer connects, as a Go node does.
	want := &bcproto.StatusResponse{Base: 1, Height: height}
	if got := client.next(t); !proto.Equal(got, want) {
		t.Fatalf("status on connect: got %v, want %v", got, want)
	}
	peer := clientSw.Peers().List()[0]
	send := func(m proto.Message) {
		t.Helper()
		if !peer.Send(p2p.Envelope{ChannelID: blocksyncChannel, Message: m}) {
			t.Fatalf("could not send %T", m)
		}
	}
	send(&bcproto.StatusRequest{})
	if got := client.next(t); !proto.Equal(got, want) {
		t.Fatalf("status on request: got %v, want %v", got, want)
	}

	// A peer with two requests pending gets no more than two blocks per round
	// trip, so the connection must not hold small messages back (celestia-core
	// flushes every 100 ms by default).
	begin := time.Now()
	for i := 0; i < 10; i++ {
		send(&bcproto.StatusRequest{})
		client.next(t)
	}
	if d := time.Since(begin); d > 500*time.Millisecond {
		t.Fatalf("10 round trips took %v", d)
	}

	// Go and celestia-rs nodes refuse a peer without the block propagation
	// and CAT mempool channels, so the server has them and drops what comes in.
	for _, ch := range []byte{0x31, 0x32, 0x40, 0x50, 0x51} {
		if !peer.NodeInfo().(p2p.DefaultNodeInfo).HasChannel(ch) {
			t.Fatalf("server does not advertise channel %#x", ch)
		}
	}
	for ch, m := range map[byte]proto.Message{
		0x32: &protomem.WantTx{TxKey: make([]byte, 32)},
		0x51: &propproto.WantParts{Height: 1},
	} {
		if !peer.Send(p2p.Envelope{ChannelID: ch, Message: m}) {
			t.Fatalf("could not send on channel %#x", ch)
		}
	}

	// Messages only a syncing node acts on must not make the server do anything.
	send(&bcproto.StatusResponse{Base: 1, Height: 99})
	send(&bcproto.NoBlockResponse{Height: 2})

	for h := int64(1); h <= height; h++ {
		send(&bcproto.BlockRequest{Height: h})
		resp, ok := client.next(t).(*bcproto.BlockResponse)
		if !ok {
			t.Fatalf("height %d: no BlockResponse", h)
		}
		stored, err := bs.LoadBlock(h).ToProto()
		if err != nil {
			t.Fatal(err)
		}
		wantBytes, _ := proto.Marshal(stored)
		gotBytes, _ := proto.Marshal(resp.Block)
		if string(gotBytes) != string(wantBytes) {
			t.Fatalf("height %d: block bytes differ from the store", h)
		}
		if resp.ExtCommit != nil {
			t.Fatalf("height %d: extended commit sent, the store has none", h)
		}
		block, err := types.BlockFromProto(resp.Block)
		if err != nil || string(block.Hash()) != string(bs.LoadBlockMeta(h).BlockID.Hash) {
			t.Fatalf("height %d: block hash differs from the stored block ID (%v)", h, err)
		}
	}

	for _, h := range []int64{0, height + 1} {
		send(&bcproto.BlockRequest{Height: h})
		want := &bcproto.NoBlockResponse{Height: h}
		if got := client.next(t); !proto.Equal(got, want) {
			t.Fatalf("height %d: got %v, want %v", h, got, want)
		}
	}
	select {
	case m := <-client.got:
		t.Fatalf("unrequested message %T", m)
	case <-time.After(200 * time.Millisecond):
	}
}

// A syncing peer keeps few requests pending (two when blocks are large), so
// the server must have the next heights loaded before they are asked for.
func TestBlockCacheReadsAhead(t *testing.T) {
	const top, ahead, size = 20, 4, 8
	var mu sync.Mutex
	loads := map[int64]int{}
	c := newBlockCache(func(h int64) proto.Message {
		mu.Lock()
		loads[h]++
		mu.Unlock()
		return &bcproto.NoBlockResponse{Height: h}
	}, func() int64 { return top }, ahead, size)
	loaded := func(h int64) int {
		mu.Lock()
		defer mu.Unlock()
		return loads[h]
	}
	waitFor := func(h int64) {
		t.Helper()
		for i := 0; loaded(h) == 0; i++ {
			if i > 1000 {
				t.Fatalf("height %d was not read ahead", h)
			}
			time.Sleep(time.Millisecond)
		}
	}

	if got := c.get(3).(*bcproto.NoBlockResponse).Height; got != 3 {
		t.Fatalf("get(3) returned height %d", got)
	}
	waitFor(3 + ahead)
	if loaded(3+ahead+1) != 0 {
		t.Fatal("read further ahead than asked")
	}
	for h := int64(3); h <= top+1; h++ {
		if got := c.get(h).(*bcproto.NoBlockResponse).Height; got != h {
			t.Fatalf("get(%d) returned height %d", h, got)
		}
	}
	waitFor(top)
	for h := int64(3); h <= top; h++ {
		if n := loaded(h); n != 1 {
			t.Fatalf("height %d loaded %d times in a sequential scan", h, n)
		}
	}
	if loaded(top+2) != 0 {
		t.Fatal("read ahead past the store height")
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if len(c.entries) > size {
		t.Fatalf("cache holds %d blocks, limit %d", len(c.entries), size)
	}
}
