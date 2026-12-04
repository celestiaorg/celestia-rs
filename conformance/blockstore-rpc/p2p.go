package main

import (
	"sync"
	"time"

	"github.com/cometbft/cometbft/blocksync"
	"github.com/cometbft/cometbft/config"
	"github.com/cometbft/cometbft/consensus/propagation"
	"github.com/cometbft/cometbft/libs/log"
	"github.com/cometbft/cometbft/libs/trace"
	"github.com/cometbft/cometbft/mempool/cat"
	"github.com/cometbft/cometbft/p2p"
	bcproto "github.com/cometbft/cometbft/proto/tendermint/blocksync"
	protomem "github.com/cometbft/cometbft/proto/tendermint/mempool"
	propproto "github.com/cometbft/cometbft/proto/tendermint/propagation"
	"github.com/cometbft/cometbft/store"
	"github.com/cometbft/cometbft/version"
	"github.com/cosmos/gogoproto/proto"
)

const (
	blocksyncChannel = blocksync.BlocksyncChannel
	// peerRate is the per-connection send and receive limit in bytes/s. The
	// celestia-core default (5 MB/s) would cap a syncing peer far below what
	// the disk delivers.
	peerRate = 1 << 30
	// maxResponses bounds the block requests being answered over all peers.
	maxResponses = 256
	// Each queued response holds a serialized block, so keep the per-peer
	// queue small, but above the ten requests a syncing peer keeps pending:
	// a smaller queue would drop responses that peer is waiting for.
	maxQueuedResponsesPerPeer = 16
	// readAhead is how many heights after a requested one are loaded too,
	// and cachedBlocks how many loaded blocks are kept.
	readAhead    = 32
	cachedBlocks = 128
	// maxLoads bounds the concurrent block reads from the store.
	maxLoads = 32
)

func blocksyncChannels() []*p2p.ChannelDescriptor {
	return []*p2p.ChannelDescriptor{{
		ID:                  blocksyncChannel,
		Priority:            30,
		SendQueueCapacity:   maxQueuedResponsesPerPeer,
		RecvBufferCapacity:  50 * 4096,
		RecvMessageCapacity: blocksync.MaxMsgSize,
		MessageType:         &bcproto.Message{},
	}}
}

// blockCache loads the heights that follow a requested one before they are
// asked for. A syncing peer keeps at most ten requests pending, and two when
// blocks are large, so without it each request would wait for a cold read.
type blockCache struct {
	load    func(height int64) proto.Message
	top     func() int64
	ahead   int64
	size    int
	reads   chan struct{}
	mu      sync.Mutex
	entries map[int64]*cachedBlock
	order   []int64
}

type cachedBlock struct {
	ready chan struct{}
	msg   proto.Message
}

func newBlockCache(load func(int64) proto.Message, top func() int64, ahead int64, size int) *blockCache {
	return &blockCache{load: load, top: top, ahead: ahead, size: size,
		reads: make(chan struct{}, maxLoads), entries: map[int64]*cachedBlock{}}
}

// get returns the response for height and starts loading the next heights.
func (c *blockCache) get(height int64) proto.Message {
	c.mu.Lock()
	e := c.entry(height)
	for h, last := height+1, min(height+c.ahead, c.top()); h <= last; h++ {
		c.entry(h)
	}
	c.mu.Unlock()
	<-e.ready
	return e.msg
}

// entry returns the cached block of height, loading it in the background when
// it is new and dropping the oldest entry when the cache is full.
func (c *blockCache) entry(height int64) *cachedBlock {
	if e, ok := c.entries[height]; ok {
		return e
	}
	e := &cachedBlock{ready: make(chan struct{})}
	c.entries[height] = e
	c.order = append(c.order, height)
	if len(c.order) > c.size {
		delete(c.entries, c.order[0])
		c.order = c.order[1:]
	}
	go func() {
		c.reads <- struct{}{}
		e.msg = c.load(height)
		<-c.reads
		close(e.ready)
	}()
	return e
}

// serveReactor is the answering half of celestia-core's block sync reactor:
// it reports the stored range and sends stored blocks, and never requests
// anything. It needs no state store and no application.
type serveReactor struct {
	p2p.BaseReactor
	store     *store.BlockStore
	cache     *blockCache
	responses chan struct{}
}

func newServeReactor(bs *store.BlockStore) *serveReactor {
	r := &serveReactor{store: bs, responses: make(chan struct{}, maxResponses)}
	r.cache = newBlockCache(r.response, bs.Height, readAhead, cachedBlocks)
	r.BaseReactor = *p2p.NewBaseReactor("BlockSync", r,
		p2p.WithIncomingQueueSize(blocksync.ReactorIncomingMessageQueueSize))
	return r
}

func (*serveReactor) GetChannels() []*p2p.ChannelDescriptor { return blocksyncChannels() }

func (r *serveReactor) status() p2p.Envelope {
	return p2p.Envelope{ChannelID: blocksyncChannel, Message: &bcproto.StatusResponse{
		Base:   r.store.Base(),
		Height: r.store.Height(),
	}}
}

// AddPeer announces the stored range, as a Go node does.
func (r *serveReactor) AddPeer(peer p2p.Peer) { peer.Send(r.status()) }

func (r *serveReactor) Receive(e p2p.Envelope) {
	switch msg := e.Message.(type) {
	case *bcproto.StatusRequest:
		e.Src.TrySend(r.status())
	case *bcproto.BlockRequest:
		// Answer off the reactor's single receive routine, so that a peer's
		// pending requests are served in parallel. A full `responses` blocks
		// that routine, which bounds the work peers can queue.
		r.responses <- struct{}{}
		go func() {
			defer func() { <-r.responses }()
			// Send, not TrySend: a dropped response stalls the peer until its
			// request times out. Send gives up after the connection's send
			// timeout, so a peer that stops reading holds a slot only briefly.
			e.Src.Send(p2p.Envelope{ChannelID: blocksyncChannel, Message: r.cache.get(msg.Height)})
		}()
	}
}

// response is the stored block, with its extended commit when the store has
// one, or NoBlockResponse.
func (r *serveReactor) response(height int64) proto.Message {
	block := r.store.LoadBlock(height)
	if block == nil {
		return &bcproto.NoBlockResponse{Height: height}
	}
	pb, err := block.ToProto()
	if err != nil {
		r.Logger.Error("stored block does not convert to proto", "height", height, "err", err)
		return &bcproto.NoBlockResponse{Height: height}
	}
	return &bcproto.BlockResponse{Block: pb, ExtCommit: r.store.LoadBlockExtendedCommit(height).ToProto()}
}

// sinkReactor owns the channels a celestia node demands of every peer (Go and
// celestia-rs refuse one without block propagation and the CAT mempool) and
// drops whatever arrives on them.
type sinkReactor struct{ p2p.BaseReactor }

func newSinkReactor() *sinkReactor {
	r := &sinkReactor{}
	r.BaseReactor = *p2p.NewBaseReactor("Sink", r)
	return r
}

func (*sinkReactor) GetChannels() []*p2p.ChannelDescriptor {
	sink := func(id byte, msg proto.Message) *p2p.ChannelDescriptor {
		return &p2p.ChannelDescriptor{ID: id, Priority: 1, RecvMessageCapacity: blocksync.MaxMsgSize, MessageType: msg}
	}
	return []*p2p.ChannelDescriptor{
		sink(cat.MempoolDataChannel, &protomem.Message{}),
		sink(cat.MempoolWantsChannel, &protomem.Message{}),
		sink(propagation.DataChannel, &propproto.Message{}),
		sink(propagation.WantChannel, &propproto.Message{}),
	}
}

// newSwitch returns a p2p switch listening on laddr whose reactors are r and
// the sink: no PEX, no address book, no working mempool, no consensus.
func newSwitch(chainID, laddr string, key *p2p.NodeKey, r p2p.Reactor, logger log.Logger) (*p2p.Switch, error) {
	cfg := config.DefaultP2PConfig()
	cfg.ListenAddress = laddr
	cfg.PexReactor = false
	cfg.AllowDuplicateIP = true
	cfg.SendRate, cfg.RecvRate = peerRate, peerRate
	// The default of 100 ms would add that much to every request round trip.
	cfg.FlushThrottleTimeout = time.Millisecond
	addr, err := p2p.NewNetAddressString(p2p.IDAddressString(key.ID(), laddr))
	if err != nil {
		return nil, err
	}
	sink := newSinkReactor()
	var channels []byte
	for _, d := range append(r.GetChannels(), sink.GetChannels()...) {
		channels = append(channels, d.ID)
	}
	info := p2p.DefaultNodeInfo{
		ProtocolVersion: p2p.NewProtocolVersion(version.P2PProtocol, version.BlockProtocol, 0),
		DefaultNodeID:   key.ID(),
		ListenAddr:      laddr,
		Network:         chainID,
		Version:         version.TMCoreSemVer,
		Channels:        channels,
		Moniker:         "blockstore-p2p",
		Other:           p2p.DefaultNodeInfoOther{TxIndex: "off"},
	}
	transport := p2p.NewMultiplexTransport(info, *key, p2p.MConnConfig(cfg), trace.NoOpTracer())
	if err := transport.Listen(*addr); err != nil {
		return nil, err
	}
	sw := p2p.NewSwitch(cfg, transport)
	sw.SetLogger(logger)
	sw.AddReactor("BLOCKSYNC", r)
	sw.AddReactor("SINK", sink)
	sw.SetNodeInfo(info)
	sw.SetNodeKey(key)
	return sw, nil
}
