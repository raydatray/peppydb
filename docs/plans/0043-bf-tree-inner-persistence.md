# 0043: Persisted dirty inner nodes and shadow-paged ID tables

**Status:** Completed

**Prerequisite:** [0042: Rename and simplify `bf-tree-inner-node`](./0042-bf-tree-inner-node-v2.md)
**Design references:** [BF-Tree inner nodes](../design/bf-tree-inner-nodes.md),
[BF-Tree leaf storage](../design/bf-tree-leaf-store.md),
[BF-Tree persistence](../design/bf-tree-persistence.md)

## Goal and scope

Make `Tree::open` and `Tree::write_snapshot` avoid full-file leaf scans while
keeping `Tree::checkpoint` strictly **`O(dirty_pages)` with zero background
compaction**:

- Make `InnerNode` self-verifying on disk (matching `Page`, `Superblock`, and
  `wal-segments`) by adding `inner_id: U32` and `crc: U32` to its header
  (16 B → 24 B). CRC32C is computed **only** when sealing a dirty inner node for
  disk write at checkpoint, and verified **only** when loading from disk at
  `Tree::open`.
- Track dirty inner nodes in one `BTreeMap<InnerId, u64>` on `Frames`, from
  node to the version it was last changed to. Splits record what they change,
  so a checkpoint never scans the frames.
- Persist the `LeafId -> PageNumber` and `InnerId -> PageNumber` mappings in
  a dedicated **`bf-tree-node-table`** crate (`lib/bf-tree-node-table/`,
  `0 unsafe`, depending only on `bf-tree-store`, `crc32c`, `thiserror`,
  `zerocopy`) storing `U64` `PageNumber`s across 1..N levels of `page_size`
  pages (`fanout = (page_size - 24) / 8`). `PendingFlush` records only the
  `O(dirty)` slot deltas (`updates`) rather than cloning `levels` on every
  checkpoint.
- Extend `bf_tree_store::State` (superblock v3) with `root`,
  `inner_table_root`, and `leaf_table_root`.
- Hold `gate.read()` across `write_through` + `Inner::install` during leaf
  splits so a checkpoint's snapshot under `gate.write()` always captures a
  consistent cut of `Inner` and `LeafMap` (model-checked in
  `lib/bf-tree/spec/Checkpoint.tla`).
- Reopen `Tree` directly from `inner_table_root` + `leaf_table_root` (0 leaf
  pages read on startup; no `tile()` or `build_inner()`), and stream
  `Tree::write_snapshot` directly from the committed tables.

- **In scope:**
  - Formal TLA+ spec `lib/bf-tree/spec/Checkpoint.{tla,cfg}` (`checkpoint-tla`).
  - Extend `InnerNode` header (`HEADER_BYTES: 16 -> 24`) with `inner_id: U32`
    and `crc: U32`, plus `InnerNode::seal(InnerId)` and
    `InnerNode::verify_checksum(&[u8])` (computed only on checkpoint write /
    open load).
  - Superblock v3 (`State` extended with `root`, `inner_table_root`,
    `leaf_table_root`).
  - New crate `lib/bf-tree-node-table` (`NodeTable`, `NodeTableError`,
    delta-based `PendingFlush`, `LoadedTable`, `slots_per_page`,
    `encode_fresh_table`), with fanout derived from `store.page_size()` (no
    hardcoded 4 KiB constants; `bf-tree` drops `crc32c` from main `deps`).
  - `Frames.dirty` (`InnerId -> version`) and `Superseded.dirty_chunks`
    (`LeafTable` chunk -> write sequence), so the checkpoint cut finds dirty
    nodes and chunks without a scan.
  - Holding `gate.read()` across `write_through` + `install` on leaf splits.
  - Wiring into `Tree::{create, checkpoint_with, open_with, write_snapshot}`
    and `FreePin` snapshot pinning for superseded inner + table pages.
  - `SimStore` crash tests and `Counting` I/O tests proving `O(dirty)`
    checkpoint and `O(inner + tables)` open.
- **Out of scope:**
  - Demand-paging `InnerNode`s on read (all `InnerNode`s load into RAM frames
    during `Tree::open`, keeping OLC reads 100% in-memory).
  - Extracting OLC (`frames.rs` + `inner.rs`) into a standalone crate.
  - Compaction or physical file shrinking.
- **Done when:**
  - A checkpoint after updating `k` leaves with no splits writes **0**
    `InnerNode` pages and `<= k` `LeafTable` chunks (`O(dirty)`).
  - A checkpoint after a split writes only the dirtied `InnerNode`(s) and their
    touched `InnerTable` chunk(s).
  - `Tree::open` reads **0** leaf pages on startup and restores exact `Inner`
    and `LeafMap` state.
  - All crash tests (`SimStore`), snapshot tests, and affected Buck2 targets
    pass.

## Approach

### Architecture and OLC integration

```mermaid
flowchart TB
    subgraph mem["In-Memory Hot Path (OLC untouched)"]
        Root["Inner.root: AtomicU64"]
        Frame["Frame[InnerId]\n• version: AtomicU64 (OLC)\n• image: ArcSwapOption&lt;Image&gt;"]
        Leaf["LeafSlot[LeafId]\n• RwLock (Base/Mini/Full)\n• page: PageNumber"]
        Root --> Frame --> Leaf
    end

    subgraph disk["PageStore (Single File, Shadow-Paged, Zero Compaction)"]
        SB["Superblock v3\n• checkpoint_id, applied_seq, write_seq\n• root: ChildRef\n• inner_table_root, leaf_table_root"]
        IT["InnerTable (NodeTable)\nInnerId -> PageNumber"]
        LT["LeafTable (NodeTable)\nLeafId -> PageNumber"]
        INP["InnerNode pages\n(24 B header w/ inner_id + crc32c)"]
        LFP["Leaf pages\n(32 B header w/ leaf + crc32c)"]
        SB --> IT --> INP
        SB --> LT --> LFP
    end

    Frame -. "split records InnerId -> version\nin Frames.dirty" .-> IT
    Leaf -. "write_through updates LeafId\n(dirties 1 chunk, 0 inner nodes)" .-> LT
```

### 1. Self-verifying `InnerNode` header (24 bytes)

Matches `Page` (`leaf: U32`, `crc: U32`), `Superblock`, and `wal-segments`:

```rust
#[derive(Debug, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct Header {
    count: U16,
    capacity: U16,
    remaining_size: U16,
    children_kind: U16,
    first_child: U64,
    /// Owning `InnerId` stamped when sealed for disk (`u32::MAX` = none).
    inner_id: U32,
    /// CRC32C of the whole node with bytes `20..24` taken as zero (`0` in RAM).
    crc: U32,
}
const _: () = assert!(size_of::<Header>() == 24);
```

- **RAM hot path:** `init`, `try_insert`, and `split_with_insert` leave
  `inner_id = u32::MAX` and `crc = 0` — zero checksum work in memory.
- **Disk write (checkpoint):** `node.seal(id)` writes `inner_id` and `crc` on a
  stack/aligned copy right before `store.write_batch`.
- **Disk read (`Tree::open`):** verifies `InnerNode::verify_checksum(bytes)` +
  `inner_id == expected_id` + `InnerNode::validate(bytes)`.

### 2. Superblock v3 (`bf_tree_store::State`)

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub checkpoint_id: u64,
    pub applied_seq: u64,
    pub write_seq: u64,
    /// Packed `ChildRef` of the tree root (same encoding as `Inner.root`).
    pub root: u64,
    /// Root page of `InnerTable` (`None` when the tree is a single-leaf root).
    pub inner_table_root: Option<PageNumber>,
    /// Root page of `LeafTable` (`None` on an uncommitted fresh store).
    pub leaf_table_root: Option<PageNumber>,
}
```

### 3. Dedicated `bf-tree-node-table` crate (`lib/bf-tree-node-table/`, `0 unsafe`)

```mermaid
flowchart BT
    store[bf-tree-store]
    nt[bf-tree-node-table] --> store
    tree["bf-tree"] --> nt & store
```

Both `LeafTable` and `InnerTable` use one concrete `NodeTable` mapping dense
`id -> Option<PageNumber>` (`u64::MAX` = empty):

```rust
/// Number of `U64` slots that fit in one table page (`(page_size - 24) / 8`).
pub fn slots_per_page(page_size: usize) -> usize;

/// Encode a contiguous table image for `Tree::write_snapshot`.
pub fn encode_fresh_table(
    page_size: usize,
    entries: &[Option<PageNumber>],
    first_page_number: u64,
) -> Result<(Option<PageNumber>, Vec<AlignedBuf>), NodeTableError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NodeTableError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("corrupt node table: {0}")]
    Corrupt(&'static str),
}

/// 24-byte header at offset 0 of every Chunk (level 0) and Directory (level 1+) page.
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct TablePageHeader {
    magic: [u8; 4],     // b"PTCK" (chunk) or b"PTDR" (directory)
    level: U32,         // 0 = chunk, 1 = dir of chunks, 2 = dir of dirs, ...
    slot_count: U32,    // active U64 slots in this page
    total_entries: U64, // total IDs in the table (root page only; 0 below)
    crc: U32,           // CRC32C of the whole page with bytes 20..24 taken as 0
}

/// Shadow-paged in-memory tracker (levels[0] = chunks, levels[1..] = directories).
#[derive(Debug)]
pub struct NodeTable {
    page_size: usize,
    fanout: usize,
    levels: Vec<Vec<PageNumber>>,
    total_entries: usize,
}

/// Delta-only uncommitted shadow write: `O(dirty)` memory, zero full-table clone.
/// Applied to `NodeTable` only after `store.commit()` succeeds; dropping on a
/// failed pre-commit hook rolls back for free.
#[derive(Debug)]
pub struct PendingFlush {
    pub root: Option<PageNumber>,
    total_entries: usize,
    /// The `(level, index, page)` of each written table page, sorted.
    updates: Vec<(usize, usize, PageNumber)>,
}

#[derive(Debug)]
pub struct LoadedTable {
    pub table: NodeTable,
    pub entries: Vec<Option<PageNumber>>,
    pub table_pages: Vec<PageNumber>,
}
```

- **Why `Vec`s:** `NodeTable.levels` uses `Vec` because disk size is currently
  unbounded (grows only once per `fanout` new leaves; convertible to fixed
  `Box<[PageNumber]>` once `max_file_bytes` is added). `PendingFlush` holds only
  `O(dirty)` deltas (`updates`) — zero cloning of
  `levels` during checkpoint. `LoadedTable` and `encode_fresh_table` run only on
  cold-path `Tree::open` and `Tree::write_snapshot`.
- **Dynamic fanout:** At 4 KiB pages, `slots_per_page = 509` (level 0 holds 509
  IDs; level 1 holds 259,081 IDs / ~1 GiB; level 2 holds 131M IDs / ~500 GiB).
  At 64 B test pages, `slots_per_page = 5`, exercising all 3 levels with ~30
  leaves.
- **In RAM (`PersistedTables`, owned by `Tree` under `self.checkpointing`):**
  - `leaves: NodeTable` (reads only dirty/grown `LeafMap.pages` chunks under `gate.write()`, keeping the `gate.write()` pause and RAM strictly `O(dirty)`)
  - `inners: NodeTable` + `inner_pages: Vec<Option<PageNumber>>` (RAM address
    book for `InnerId -> PageNumber` so rewriting one dirty chunk never reads
    the old chunk back from disk)

### 4. Dirty tracking on `Frame` + split/checkpoint consistency

- **`Frames.dirty: Mutex<BTreeMap<InnerId, u64>>`:** `alloc` records a new node
  at version 0, and dropping a `FrameWrite` that has a draft records the version
  it publishes. Frames loaded from disk are not recorded. The cut copies the
  entries and leaves the map alone; after the commit, an entry is removed only
  if its version is still the committed one. A split between the cut and the
  commit therefore stays recorded, and a failed checkpoint has nothing to
  restore.
- **Why a mutex:** splits hold the gate shared, so several can record at once,
  and the removal after the commit runs beside new splits. The compare and the
  removal must be one step.
- **Why a `BTreeMap`:** iterating a `HashMap` costs its capacity, so one bulk
  load would slow every later cut.
- **Dirty leaf chunks:** `Superseded.dirty_chunks: BTreeMap<usize, u64>`, from
  `LeafTable` chunk to its latest write sequence, under the `superseded` mutex
  that `write_through` already takes. Rewriting one leaf many times leaves one
  entry.
- **Split consistency:** `Tree::split_leaf` holds `gate.read()` across both
  `write_through` and `Inner::install`, so checkpoint's `gate.write()` always
  snapshots a consistent cut where every split leaf in `LeafMap` has its
  separator installed in `Inner`.

### 5. Checkpoint, reopen, and snapshot flows

- **`Tree::checkpoint_with`:**
  1. Flush dirty mini-pages and dirty full pages.
  2. Under `gate.write()`: capture `(written, captured, root)`, copy the dirty
     frames (`(InnerId, version, Arc<Image>)`), and copy the dirty leaf chunk
     indices + their leaf `PageNumber`s. *(Release `gate` before disk I/O.)*
  3. Seal and shadow-write dirty `InnerNode` pages + update `inner_pages`,
     marking affected `InnerTable` chunks dirty.
  4. Flush dirty chunks and directory pages of `LeafTable` and `InnerTable` via
     `store.write_batch`, collecting replaced inner/table `PageNumber`s.
  5. `store.sync()` -> `before_commit(...)` -> `store.commit(&next_state)`.
  6. Remove the committed entries from both dirty maps and free superseded
     leaf, inner, and table pages under `FreePin`.
- **`Tree::open_with`:**
  1. Read `State` from superblock.
  2. Load `LeafTable` (verifying CRC32C) -> populate `LeafMap.pages`.
  3. Load `InnerTable` (verifying CRC32C) -> read each referenced `InnerNode`
     page (verifying CRC32C, `inner_id`, and `InnerNode::validate`) into
     `Frames` (version 0, not dirty), set `Inner.root = state.root`.
  4. Free every `PageNumber` in `0..store.page_count()` not referenced by the
     live leaves, inner nodes, or table pages.
- **`Tree::write_snapshot`:**
  1. Hold `_pin = self.leaves.pin_frees()` and read `state = store.state()`.
  2. Read committed `LeafTable` and `InnerTable` from `state`.
  3. Stream live leaf pages (`0..L`), live inner pages (`L..L+I`), freshly
     re-indexed `LeafTable` and `InnerTable` pages, and the updated superblock.

## Decisions and trade-offs

- **CRC32C inside `InnerNode` header (24 B) instead of external wrapper /
  `InnerSlot`:** Matches `Page`, `Superblock`, and `wal-segments`; keeps
  `NodeTable` non-generic (`U64` slots only); costs zero CPU on in-memory reads
  and writes (computed only on checkpoint write and verified only on open).
- **Dynamic `slots_per_page(page_size)`:** Keeps `NodeTable` page-size-agnostic
  and makes multi-level directory tests fast on 64 B pages.
- **Dirty `InnerNode`s + shadow-paged `NodeTable` vs. base + delta manifest:**
  Zero background compaction, strictly `O(dirty)` checkpoints (0 inner nodes
  written when no splits occur), and zero `build_inner()` work on `Tree::open`.

## Proposed commit stack

### `[1/8][bf-tree-inner-persistence][plan] draft dirty inner-node and paged table persistence plan`

- **Purpose:** Record Plan 0043 (`docs/plans/0043-bf-tree-inner-persistence.md`).

### `[2/8][bf-tree-inner-persistence][spec] model-check checkpoint and page reclamation in TLA+`

- **Purpose:** Exhaustively model-check concurrent splits (`gate.read()` across
  `write_through + install`), checkpoint cuts (`gate.write()`, the dirty map),
  aborted checkpoints, `FreePin` snapshot reclamation, and crash/reopen in
  `lib/bf-tree/spec/Checkpoint.{tla,cfg}`.
- **Verification:** `tools/buck2 test //lib/bf-tree:checkpoint-tla`.

### `[3/8][bf-tree-inner-persistence][inner-header] add inner_id and crc32c seal/verify to InnerNode header`

- **Purpose:** Extend `InnerNode` header from 16 B to 24 B (`inner_id: U32`,
  `crc: U32`), add `seal(InnerId)` and `verify_checksum(&[u8])`, enforce
  `inner_capacity <= leaf_capacity`, and update `bf-tree-inner-node` and
  `bf-tree` config tests.
- **Verification:** `tools/buck2 test //lib/bf-tree-inner-node/... //lib/bf-tree/...`.

### `[4/8][bf-tree-inner-persistence][superblock] extend State with root and table roots (v3)`

- **Purpose:** Add `root: u64`, `inner_table_root: Option<PageNumber>`, and
  `leaf_table_root: Option<PageNumber>` to `bf_tree_store::State` (superblock
  v3, 80 B encoded).
- **Verification:** `bf-tree-store`, `bf-tree-store-file`, `bf-tree-store-mem`,
  `bf-tree-store-sim`, and `SuperblockCommit` TLA+.

### `[5/8][bf-tree-inner-persistence][node-table] extract shadow-paged bf-tree-node-table crate`

- **Purpose:** Add `lib/bf-tree-node-table` (`NodeTable`, `NodeTableError`,
  delta-based `PendingFlush`, `LoadedTable`, `slots_per_page`,
  `encode_fresh_table`) supporting arbitrary-height CRC32C-checked chunk +
  directory pages with `O(dirty)` memory and disk I/O (`0 unsafe`).
- **Core changes:** `src/lib.rs` decides which table pages to read and rewrite.
  `src/layout.rs` defines the bytes of one page and does no I/O.
- **Verification:** `tools/autocargo --check`,
  `tools/buck2 test //lib/bf-tree-node-table/...`.

### `[6/8][bf-tree-inner-persistence][checkpoint] track dirty frames and flush inner nodes + tables at checkpoint`

- **Purpose:** Add the two dirty maps, hold `gate.read()` across
  `write_through + install` on leaf splits, and wire `LeafTable` + `InnerTable`
  flushing and `FreePin` reclamation into `Tree::create` and
  `Tree::commit_written`.

### `[7/8][bf-tree-inner-persistence][open] open Tree and stream snapshots from persisted tables`

- **Purpose:** Switch `Tree::open_with` and `Tree::write_snapshot` to load from
  `inner_table_root` + `leaf_table_root` (0 leaf pages read on open), add
  `Tree::verify_leaves()`, retire old full-scan `select()`/`tile()`/`build_inner()`,
  and add `Counting` I/O + `SimStore` crash + table/inner damage tests.

### `[8/8][bf-tree-inner-persistence][docs] update inner-node and persistence design docs and finalize plan`

- **Purpose:** Update `docs/design/bf-tree-inner-nodes.md` (24 B header +
  `inner-node-layout.excalidraw.svg`), `docs/design/bf-tree-persistence.md`,
  `docs/design/bf-tree-leaf-store.md`, and finalize Plan 0043.

## Open questions (resolved)

1. **`Tree::open` leaf-damage tests:** Resolved — reflect reality: leaf
   corruption is checked on read and via `Tree::verify_leaves()`, while
   open-time damage tests cover `LeafTable`, `InnerTable`, and `InnerNode`
   pages.
2. **Retiring `open.rs::select()` / `tile()` / `build_inner()`:** Resolved —
   remove the old full-scan recovery code in Diff 7 once persisted tables
   replace it.
3. **`inner_capacity <= page_size`:** Resolved — enforce
   `inner_capacity <= leaf_capacity` in `TreeConfig::validate` and
   `Superblock::validate`.

## Verification strategy

| Check | Command or procedure | Expected result |
| --- | --- | --- |
| Formatting | `tools/fmt.sh` | Clean |
| Clippy & unsafe allowlist | `tools/clippy.sh` | All targets clean |
| Generated Cargo manifests | `tools/autocargo --check` | Clean |
| TLA+ specs (`Checkpoint`, `SuperblockCommit`) | `tools/buck2 test //lib/bf-tree:checkpoint-tla //lib/bf-tree-store:superblock-commit-tla` | 0 errors |
| Affected Buck2 targets | `tools/buck2 uquery 'kind("rust_library\|rust_test\|go_test\|peppy_tla_test", rdeps(//bin/... + //lib/... + //proto/..., owner("lib/bf-tree-inner-node/src/lib.rs") + owner("lib/bf-tree-node-table/src/lib.rs") + owner("lib/bf-tree/src/lib.rs") + owner("lib/bf-tree-store/src/lib.rs")))' \| xargs tools/buck2 test` | All affected targets pass |

## Progress

- [x] Agree on the design and commit stack with the user.
- [x] `[1/8][bf-tree-inner-persistence][plan] draft dirty inner-node and paged table persistence plan`
- [x] `[2/8][bf-tree-inner-persistence][spec] model-check checkpoint and page reclamation in TLA+`
- [x] `[3/8][bf-tree-inner-persistence][inner-header] add inner_id and crc32c seal/verify to InnerNode header`
- [x] `[4/8][bf-tree-inner-persistence][superblock] extend State with root and table roots (v3)`
- [x] `[5/8][bf-tree-inner-persistence][node-table] extract shadow-paged bf-tree-node-table crate`
- [x] `[6/8][bf-tree-inner-persistence][checkpoint] track dirty frames and hold gate across splits`
- [x] `[7/8][bf-tree-inner-persistence][open] persist dirty inner nodes and tables, open and snapshot from tables`
- [x] `[8/8][bf-tree-inner-persistence][docs] update inner-node and persistence design docs and finalize plan`
- [x] Complete verification and update design docs.

## Discoveries and plan changes

- **`Checkpoint.tla` bounds:** Deterministic `MinPage(free_pages)` (matching
  `PageStore::alloc()`'s free-list allocation) and `MaxCheckpoints = 3` keep
  exhaustive checking to 3,006,088 states generated and 906,448 distinct
  (depth 21).
- **Standalone `bf-tree-node-table` crate:** `NodeTable` lives in its own crate
  (`0 unsafe`), and `bf-tree` drops `crc32c` from its production `deps`.
  `PendingFlush` holds sparse `(level, slot_idx, PageNumber)` deltas, so a
  checkpoint clones neither table. The crate was first named
  `bf-tree-page-table`; the review renamed it, because it finds nodes and "page"
  should mean only a block on disk.
- **Dirty tracking changed in review.** The first version compared
  `Frame.persisted_ver` with `version` for every frame, so the cut was
  `O(inner nodes)` and not `O(dirty)`. `Superseded.dirty_chunks` was a list with
  one entry per leaf write. Both are now maps that hold one entry per changed
  node or chunk.
- **The version in the map is load-bearing.** With the version check removed
  from the model's commit step, TLC reports a `DirtyNotLost` violation: a split
  between the cut and the commit is forgotten.
- **The leaf pass is still `O(leaves)`.** `checkpoint_with` visits every leaf ID
  to find buffered records, without the gate. This predates the plan and is left
  for the `LeafMap` rework.
- **Snapshots must check what they copy.** Before this plan, `write_snapshot`
  validated every page through `select`. The table-based version did not, so a
  damaged leaf would have reached every replica built from the snapshot.
- **`NodeTable` height growth:** Growing from one level to two or three clears
  `total_entries` on the former root page and rewrites the partly filled last
  chunk or directory. 64-byte pages (`fanout = 5`) cover it.
- **Diffs 4 to 6 did not pass their tests on their own.** The store rejects
  `inner_capacity > page_size` from Diff 4, but two bulk-build tests that Diff 7
  removes still used 4096-byte inner nodes over 256-byte pages. Diff 4 now
  adjusts them.
- **Verification outcomes:**
  - `tools/fmt.sh`, `tools/clippy.sh` (50 targets), and
    `tools/autocargo --check` (24 files) are clean.
  - TLA+: `checkpoint-tla` and `superblock-commit-tla` report no error.
  - Affected Buck2 targets: 33 of 34 pass, including `bf-tree` (178 tests),
    `engine` (43), and `server-raft` (75).
  - `//lib/server:server-unittest` failed in that parallel run: two
    leader-transfer tests timed out. It passes alone (4 of 4 runs). With three
    copies running at once it fails with and without this stack: 12 of 30 runs
    on the parent of Diff 1, and 5 of 15 on Diff 8.
