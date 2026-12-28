# peppydb
a strongly consistent, distributed key-value database built on a custom [bf-tree](docs/design/bf-tree-structure.md) storage engine, loosely inspired by [zippydb](docs/references.md#zippydb-engineering-overview)

**strictly for fun** - don't take it too seriously, and definitely do not put real data in it

## architecture 

![peppydb architecture](docs/design/assets/system-overview.excalidraw.svg)

*(solid boxes exist today, dashed boxes are planned or future side quests)*

## whats built so far

- **storage engine (rust):** custom concurrent bf-Tree with mini-pages, a circular buffer, checkpoints, snapshots, and a write-ahead log (`lib/bf-tree`, `lib/engine`).
- **`p-servers` (rust):** `peppydb serve` wraps the engine in grpc (`peppydb.kv.v1`) with raft replication (`openraft`), dynamic membership, streaming snapshots, and Prometheus metrics (`lib/server`, `lib/server-raft`).
- **`p-gateways` & `p-load` (go):** stateless leader-tracking grpc gateway (`bin/peppydb-gateway`), load generator (`bin/peppydb-load`), and a Porcupine linearizability checker with fault injection (`lib/lincheck`).
- **next up:** multi-shard `p-servers` (multiple bf-trees per server sharing a leased memory buffer pool), `μ-shards` attached to `p-shards`, `p-placement` backed by etcd

## building and running

everything builds with [buck2](docs/design/build-system.md) (pinned via dotslash: `brew install dotslash`). toolchains are downloaded automatically

```sh
# run all tests
tools/buck2 test //bin/... //lib/... //proto/...

# run a local single-node server
tools/buck2 run //bin/peppydb:peppydb -- serve --data-dir /tmp/peppy --bootstrap
```

## docs

- [architecture & code layout](docs/design/architecture.md)
- [design docs](docs/design/) (bf-tree, engine, raft, gateway, build system)
- [plans](docs/plans/) (historical agentic development stack plans)
- [references](docs/references.md)

## license

whatever you want to do with it - just don't steal it (or pass it off as your own)
