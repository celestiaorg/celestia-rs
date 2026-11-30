// Command blockstore-rpc serves a stopped node's blockstore.db and state.db
// read-only over CometBFT's JSON-RPC: /block, /commit, /validators,
// /consensus_params, /header, /blockchain (celestia-core's inspect routes)
// plus a minimal /status. With -p2p-laddr it is also a p2p peer that serves
// block sync (p2p.go). No application: a block source inside the VPC.
//
//	blockstore-rpc -dir /data/bs -backend pebbledb -chain-id celestia -laddr tcp://0.0.0.0:26657 \
//		-p2p-laddr tcp://0.0.0.0:26656 -node-key /data/p2p/node_key.json
package main

import (
	"context"
	"flag"
	"fmt"
	"os"

	"github.com/cockroachdb/pebble"
	"github.com/cometbft/cometbft/config"
	"github.com/cometbft/cometbft/inspect/rpc"
	"github.com/cometbft/cometbft/libs/log"
	"github.com/cometbft/cometbft/p2p"
	ctypes "github.com/cometbft/cometbft/rpc/core/types"
	"github.com/cometbft/cometbft/rpc/jsonrpc/server"
	rpctypes "github.com/cometbft/cometbft/rpc/jsonrpc/types"
	"github.com/cometbft/cometbft/state"
	blocknull "github.com/cometbft/cometbft/state/indexer/block/null"
	txnull "github.com/cometbft/cometbft/state/txindex/null"
	"github.com/cometbft/cometbft/store"
	"github.com/syndtr/goleveldb/leveldb/opt"

	dbm "github.com/cometbft/cometbft-db"
)

func main() {
	dir := flag.String("dir", "", "directory holding blockstore.db and state.db")
	backend := flag.String("backend", "pebbledb", "database backend: pebbledb or goleveldb")
	chainID := flag.String("chain-id", "celestia", "chain ID reported by /status")
	laddr := flag.String("laddr", "tcp://0.0.0.0:26657", "listen address")
	p2pLaddr := flag.String("p2p-laddr", "", "also serve block sync to p2p peers on this address, e.g. tcp://0.0.0.0:26656")
	nodeKey := flag.String("node-key", "node_key.json", "p2p node key file; created if missing")
	flag.Parse()
	if *dir == "" {
		flag.Usage()
		os.Exit(2)
	}
	logger := log.NewTMLogger(log.NewSyncWriter(os.Stderr))
	bsDB, err := openArchive("blockstore", *dir, *backend)
	if err != nil {
		fail(err)
	}
	sDB, err := openArchive("state", *dir, *backend)
	if err != nil {
		fail(err)
	}
	bs := store.NewBlockStore(bsDB)
	ss := state.NewStore(sDB, state.StoreOptions{})
	fmt.Fprintf(os.Stderr, "block store: base %d, height %d\n", bs.Base(), bs.Height())

	if *p2pLaddr != "" {
		key, err := p2p.LoadOrGenNodeKey(*nodeKey)
		if err != nil {
			fail(err)
		}
		sw, err := newSwitch(*chainID, *p2pLaddr, key, newServeReactor(bs),
			log.NewFilter(logger, log.AllowInfo()).With("module", "p2p"))
		if err != nil {
			fail(err)
		}
		if err := sw.Start(); err != nil {
			fail(err)
		}
		fmt.Fprintf(os.Stderr, "block sync peer: %s@%s\n", key.ID(), *p2pLaddr)
	}

	cfg := config.DefaultRPCConfig()
	cfg.ListenAddress = *laddr
	routes := rpc.Routes(*cfg, ss, bs, &txnull.TxIndex{}, &blocknull.BlockerIndexer{}, logger)
	routes["status"] = server.NewRPCFunc(func(*rpctypes.Context) (*ctypes.ResultStatus, error) {
		return status(bs, *chainID), nil
	}, "")
	srv := rpc.Server{Addr: *laddr, Handler: rpc.Handler(cfg, routes, logger), Config: cfg, Logger: logger}
	fail(srv.ListenAndServe(context.Background()))
}

func openArchive(name, dir, backend string) (dbm.DB, error) {
	switch dbm.BackendType(backend) {
	case dbm.PebbleDBBackend:
		return dbm.NewPebbleDBWithOpts(name, dir, &pebble.Options{ReadOnly: true})
	case dbm.GoLevelDBBackend:
		return dbm.NewGoLevelDBWithOpts(name, dir, &opt.Options{ReadOnly: true})
	default:
		return nil, fmt.Errorf("unsupported archive database backend %q", backend)
	}
}

// status reports the stored range; latest and earliest come from the block
// store, so a client sees heights above it as "not yet available".
func status(bs *store.BlockStore, chainID string) *ctypes.ResultStatus {
	r := &ctypes.ResultStatus{NodeInfo: p2p.DefaultNodeInfo{
		DefaultNodeID: "0000000000000000000000000000000000000000",
		Network:       chainID,
		Moniker:       "blockstore-rpc",
		Other:         p2p.DefaultNodeInfoOther{TxIndex: "off"},
	}}
	if m := bs.LoadBlockMeta(bs.Height()); m != nil {
		r.SyncInfo.LatestBlockHash = m.BlockID.Hash
		r.SyncInfo.LatestAppHash = m.Header.AppHash
		r.SyncInfo.LatestBlockHeight = m.Header.Height
		r.SyncInfo.LatestBlockTime = m.Header.Time
	}
	if m := bs.LoadBaseMeta(); m != nil {
		r.SyncInfo.EarliestBlockHash = m.BlockID.Hash
		r.SyncInfo.EarliestAppHash = m.Header.AppHash
		r.SyncInfo.EarliestBlockHeight = m.Header.Height
		r.SyncInfo.EarliestBlockTime = m.Header.Time
	}
	return r
}

func fail(err error) {
	fmt.Fprintln(os.Stderr, err)
	os.Exit(1)
}
