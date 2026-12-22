# 0041: Split `bf-tree-store` backends into sub-crates, model-check superblock commits, and prepare for larger pages & `io_uring`

**Status:** Complete

**Design references:** [BF-Tree leaf storage](../design/bf-tree-leaf-store.md),
[BF-Tree persistence](../design/bf-tree-persistence.md),
[Build system](../design/build-system.md)

## Goal and scope

`bf-tree-store` (1,247 non-test LOC across 5 files; 952 test LOC across 7
files; `0 unsafe`) currently bundles the `PageStore` trait, dual-superblock
codec, and all three backends (`MemStore`, `FileStore`, `SimStore`) into one
crate with a `feature_variants = { "sim": ... }` workaround in `BUCK`. Auditing
the crate surfaces five improvements:

1. **Per-backend crate boundaries (`bf-tree-store-{mem,file,sim}`):**
   - Splitting each backend into its own small crate gives finer Buck2 target
     granularity, eliminates the `feature_variants = { "sim": ... }`
     duplication in `bf-tree-store/BUCK`, isolates `libc` to
     `bf-tree-store-file`, leaves `bf-tree-store` as a pure trait + superblock
     crate, and sets the exact pattern for a future Linux-only
     `lib/bf-tree-store-uring/` crate (`io_uring` + `unsafe` isolated to one
     crate).
   - `bf-tree` continues re-exporting `FileStore`, `Io`, `MemStore`, and
     `SimStore`, so `engine` and `server` need zero changes.
2. **Double writes and heap allocation under `self.free.lock()` in `FileStore::alloc()`:**
   - When the free list is empty, `FileStore::alloc()` allocates
     `vec![0; page_size]` on the heap and synchronously `pwrite`s zeros to disk
     while holding `self.free.lock()`—immediately before `LeafMap::write_through`
     overwrites that exact page with real data.
   - Extending the file with `File::set_len` updates the authoritative file
     length in metadata alone (sparse holes read as zeros on Unix), cutting
     growth writes in half and eliminating the per-alloc heap allocation.
3. **Per-commit heap allocations and `O_DIRECT` bounce copies:**
   - `FileStore::commit()`, `create_with()`, and `open_with()` allocate
     `vec![0; 4096]` / `vec![0; 8192]` on the heap and then bounce-copy them
     under `Io::Direct` because `Vec<u8>` is not 4 KiB-aligned.
   - Stack-allocated `AlignedBlock` (`#[repr(C, align(4096))]`) removes both
     the heap allocation and the bounce copy.
   - Aligning `bf-tree`'s thread-local `Scratch` to 4096 B eliminates bounce
     copies on every `Io::Direct` page read/write.
4. **Artificial `page_size == 4096` lock-in and missing batch write hook:**
   - `check_direct()` rejects `page_size != 4096` even though the on-disk
     format (`Superblock::page_size: u32`, `PAGES_OFFSET = 8192`) and bounce
     buffer already support any multiple of 4096 B (8/16/32 KiB).
   - Grouping `PageStore` methods logically (metadata, allocation, page I/O,
     durability) and adding a default `PageStore::write_batch(&self, pages)`
     called from `LeafMap::write_through` prepares for a future `IoUringStore`.
5. **Formal verification of ping-pong superblock crash recovery:**
   - Adding `spec/SuperblockCommit.tla` (`peppy_tla_test`) exhaustively checks
     the dual-superblock `checkpoint_id % 2` commit protocol across chained
     crashes, torn copies, and reopens.

- **In scope:**
  - `lib/bf-tree-store/`: pure trait + superblock crate (`PageStore`,
    `PageNumber`, `StoreError`, `Superblock`, `State`, shared `contract` test
    suite, and `spec/SuperblockCommit.{tla,cfg}` via `peppy_tla_test`). Drops
    `libc`, `bf-tree-sync`, and `feature_variants` from its `BUCK` file.
  - `lib/bf-tree-store-mem/`: `MemStore` (`deps`: `bf-tree-store`,
    `bf-tree-sync`).
  - `lib/bf-tree-store-file/`: `FileStore`, `Io`, `AlignedBlock` (`deps`:
    `bf-tree-store`, `bf-tree-sync`, `libc`, `zerocopy`), with `File::set_len`
    in `alloc()`, stack `AlignedBlock` in `create_with`/`open_with`/`commit`,
    and `page_size.is_multiple_of(4096)` in `check_direct()`.
  - `lib/bf-tree-store-sim/`: `SimStore`, `SimImage`, `CommitFault`, `SECTOR`
    (`deps`: `bf-tree-store`).
  - `lib/bf-tree/`: update `BUCK` deps and re-exports, 4 KiB-align `Scratch`,
    and use `write_batch` in `LeafMap::write_through`.
  - Refresh `docs/design/bf-tree-leaf-store.md`.
- **Out of scope:**
  - Implementing `lib/bf-tree-store-uring/` (this stack establishes the crate
    split, `write_batch` seam, and 4 KiB buffer alignment without adding
    Linux-only `io-uring` dependencies).
  - Lifting `bf-tree-page::MAX_CAPACITY` above 4096 B.
  - Replacing `bf_tree_sync::Table<AtomicBool>` (deferred until max file size
    / `Table<T>` retirement).
  - Extracting `superblock.rs` into its own crate.
- **Done when:**
  - `tools/fmt.sh`, `tools/clippy.sh`, `tools/autocargo --check`,
    `SuperblockCommit` TLC model check, and all affected Buck2 targets pass.
  - Zero heap allocations occur in `FileStore::{alloc, read, write, commit}`.
  - `FileStore` accepts any 4 KiB-multiple `page_size` under `Io::Direct`.

## Approach

### 1. Crate graph

```mermaid
flowchart BT
    page[bf-tree-page]
    sync[bf-tree-sync]
    store["bf-tree-store\nPageStore · Superblock · State · TLA+"] --> page
    mem["bf-tree-store-mem\nMemStore"] --> store & sync
    file["bf-tree-store-file\nFileStore · Io · AlignedBlock"] --> store & sync
    sim["bf-tree-store-sim\nSimStore · SimImage"] --> store
    uring["bf-tree-store-uring (future)\nIoUringStore"] -.-> store
    tree["bf-tree"] --> store & mem & file
    tree -. "test_deps & bf-tree-sim" .-> sim
```

### 2. Grouped `PageStore` trait (`write_batch`) and shared contract

```rust
// lib/bf-tree-store/src/lib.rs
pub trait PageStore: Send + Sync + std::fmt::Debug {
    // Metadata
    fn superblock(&self) -> &Superblock;
    fn page_size(&self) -> usize;
    fn page_count(&self) -> u64;
    fn state(&self) -> State;

    // Allocation
    fn alloc(&self) -> Result<PageNumber, StoreError>;
    fn free(&self, page_number: PageNumber) -> Result<(), StoreError>;

    // Page I/O
    fn read(&self, page_number: PageNumber, buf: &mut [u8]) -> Result<(), StoreError>;
    fn read_run(&self, first: PageNumber, buf: &mut [u8]) -> Result<(), StoreError> { /* ... */ }
    fn write(&self, page_number: PageNumber, buf: &[u8]) -> Result<(), StoreError>;
    fn write_batch(&self, pages: &[(PageNumber, &[u8])]) -> Result<(), StoreError> {
        pages
            .iter()
            .try_for_each(|&(page_number, buf)| self.write(page_number, buf))
    }

    // Durability & commit
    fn sync(&self) -> Result<(), StoreError>;
    fn commit(&self, state: &State) -> Result<(), StoreError>;
}
```

- `bf-tree-store::contract::verify(factory)` runs the shared `PageStore`
  contract tests (allocation, reuse, errors, `read_run`, `write_batch`,
  `commit` ordering, concurrency) from each backend crate's unit tests—and
  from any future `bf-tree-store-uring` crate—using only `std`.
- `LeafMap`'s thread-local `Scratch` uses `#[repr(C, align(4096))]` buffers so
  `Io::Direct` reads/writes hit the zero-copy `aligned(buf)` path, and
  `LeafMap::write_through` submits writes via `self.store.write_batch(&batch)`.

### 3. Zero-allocation `FileStore`, `set_len` growth, and `O_DIRECT` alignment

```rust
// lib/bf-tree-store-file/src/lib.rs
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
#[repr(C, align(4096))]
struct AlignedBlock([u8; DIRECT_ALIGN]);

fn check_direct(io: Io, page_size: usize) -> Result<(), StoreError> {
    if io == Io::Direct {
        if !cfg!(target_os = "linux") {
            return Err(StoreError::DirectIo("direct I/O requires Linux"));
        }
        if page_size == 0 || !page_size.is_multiple_of(DIRECT_ALIGN) {
            return Err(StoreError::DirectIo(
                "direct I/O requires a multiple of 4096-byte pages",
            ));
        }
    }
    Ok(())
}
```

- `FileStore::alloc()` calls `self.file.set_len(self.offset(index + 1))`
  instead of allocating and writing a zeroed `Vec<u8>`.
- `FileStore::{create_with, open_with, commit}` use stack-allocated
  `AlignedBlock` / `[AlignedBlock; 2]` (zero heap allocations, zero bounce copy).

### 4. TLA+ model checking of dual-superblock commits (`spec/SuperblockCommit.tla`)

```mermaid
stateDiagram-v2
    [*] --> Idle: copy[0]=0 (intact), copy[1]=0 (intact)
    Idle --> PagesWritten: WritePage(p)
    PagesWritten --> PagesSynced: Sync()
    PagesSynced --> CopyWriting: WriteSuperblock(next_id % 2)
    CopyWriting --> Idle: SyncSuperblock -> committed = next_id
    PagesWritten --> Crashed: Crash (unsynced pages drop/land/tear)
    CopyWriting --> Crashed: Crash (target copy drops/lands/tears)
    Crashed --> Idle: Reopen (Superblock::select)
```

Invariants checked by TLC across all reachable multi-crash chains:
- **`AlwaysOneIntact`:** At least one of `copy[0]`, `copy[1]` is valid and
  synced (`Superblock::select` never fails with `NoSuperblock`).
- **`SlotSafety`:** A commit targeting `(committed + 1) % 2` never overwrites
  the sole intact copy after a torn crash.
- **`MonotonicCommit`:** `committed` (`checkpoint_id`) never regresses across
  crashes and reopens.
- **`CommittedPagesDurable`:** Every page covered by a selected superblock is
  durable and untorn.

## Decisions and trade-offs

- **Split backends into `bf-tree-store-{mem,file,sim}` sub-crates:**
  Matches the `bf-tree-*` crate granularity, removes `feature_variants` from
  `bf-tree-store/BUCK`, isolates `libc` to `bf-tree-store-file`, and gives
  future `bf-tree-store-uring` a clean home.
- **Keep `superblock.rs` inside `bf-tree-store`:** 168 LOC, part of the
  `PageStore` contract (`superblock()`, `state()`, `commit()`), shared by
  `FileStore`, `SimStore`, and `bf-tree::Tree::write_snapshot`.
- **Use `File::set_len` on `FileStore::alloc()`:** Eliminates 2× write
  amplification and heap allocation under `self.free.lock()`; out-of-space
  errors surface on `write()`, which `LeafMap::write_through` already handles.
- **TLA+ scoped to `SuperblockCommit.tla`:** Exhaustively verifies the
  ping-pong crash/tear state machine in ~1 s via `peppy_tla_test`; full
  shadow-paging TLA+ is deferred to the `bf-tree` audit.

## Proposed commit stack

### `[1/8][bf-tree-store-v2][plan] draft store v2 simplification and crate split plan`

- **Purpose:** Record the crate split, `PageStore` updates, `FileStore`
  zero-alloc improvements, TLA+ spec scope, and stack plan in
  `docs/plans/0041-bf-tree-store-v2.md`.
- **Core changes:** Add `docs/plans/0041-bf-tree-store-v2.md`.
- **Verification:** Plan review.

### `[2/8][bf-tree-store-v2][spec] model-check dual-superblock commits in TLA+`

- **Purpose:** Exhaustively verify the ping-pong superblock commit and
  crash-recovery protocol across chained crashes and torn writes.
- **Core changes:**
  - Add `lib/bf-tree-store/spec/SuperblockCommit.{tla,cfg}`.
  - Declare `peppy_tla_test` in `lib/bf-tree-store/BUCK`.
- **Verification:** `tools/buck2 test //lib/bf-tree-store:superblock-commit-tla`
  and `tools/autocargo --check`.

### `[3/8][bf-tree-store-v2][trait] group PageStore, add write_batch, align Scratch, and expose shared contract`

- **Purpose:** Group `PageStore` methods logically, add `write_batch`, 4 KiB-align
  `bf-tree`'s `Scratch`, and expose `bf_tree_store::contract` so each backend
  sub-crate can run the shared `PageStore` contract tests.
- **Core changes:**
  - `lib/bf-tree-store/src/lib.rs`: reorder `PageStore` methods, add
    `write_batch`, export `check_buffer` / `check_commit_order` and
    `pub mod contract`.
  - Remove `lib/bf-tree-store/src/tests/crc.rs`.
  - `lib/bf-tree/src/leaf_map.rs`: 4 KiB-align `Scratch`, use `write_batch` in
    `write_through`.
- **Verification:** `tools/buck2 test //lib/bf-tree-store/... //lib/bf-tree/...`.

### `[4/8][bf-tree-store-v2][sim] extract SimStore into lib/bf-tree-store-sim and drop sim feature variant`

- **Purpose:** Give `SimStore` its own crate and remove `feature_variants` from
  `lib/bf-tree-store/BUCK` before extracting `mem` and `file` (avoiding a
  two-version `bf-tree-store` diamond in `bf-tree:bf-tree-sim`).
- **Core changes:**
  - Create `lib/bf-tree-store-sim/{BUCK,src/lib.rs,src/tests.rs}` with contract
    + sim tests.
  - Remove `lib/bf-tree-store/src/sim.rs` and `feature_variants` from
    `lib/bf-tree-store/BUCK`.
  - Update `lib/bf-tree/BUCK` (`test_deps` and `sim` variant depend on
    `//lib/bf-tree-store-sim:bf-tree-store-sim`) and re-export `SimStore` /
    `SimImage` / `CommitFault` / `SECTOR`; run `tools/autocargo`.
- **Verification:** `tools/autocargo --check`, `tools/fmt.sh`, `tools/clippy.sh`,
  and `tools/buck2 test //lib/bf-tree-store/... //lib/bf-tree-store-sim/... //lib/bf-tree/...`.

### `[5/8][bf-tree-store-v2][mem] extract MemStore into lib/bf-tree-store-mem`

- **Purpose:** Give `MemStore` its own minimal crate depending only on
  `bf-tree-store` and `bf-tree-sync`, and avoid allocating a page buffer on
  free-list reuse in `MemStore::alloc`.
- **Core changes:**
  - Create `lib/bf-tree-store-mem/{BUCK,src/lib.rs}` running
    `bf_tree_store::contract::verify`.
  - Remove `lib/bf-tree-store/src/mem.rs`; wire `lib/bf-tree/BUCK` and
    re-export `MemStore` from `bf-tree`; run `tools/autocargo`.
- **Verification:** `tools/autocargo --check` and
  `tools/buck2 test //lib/bf-tree-store/... //lib/bf-tree-store-mem/... //lib/bf-tree/...`.

### `[6/8][bf-tree-store-v2][file] extract FileStore into lib/bf-tree-store-file with set_len and stack AlignedBlock`

- **Purpose:** Give `FileStore` its own crate (isolating `libc` and leaving
  `bf-tree-store` free of `libc` and `bf-tree-sync`), remove runtime heap
  allocations and redundant zero-writes, and relax `O_DIRECT` page-size
  validation to multiples of 4096 B.
- **Core changes:**
  - Create `lib/bf-tree-store-file/{BUCK,src/lib.rs,src/tests/...}` with
    `set_len` in `alloc()`, stack `AlignedBlock` in
    `create_with`/`open_with`/`commit`, `is_multiple_of(4096)` in
    `check_direct()`, and contract + file + direct tests.
  - Remove `lib/bf-tree-store/src/file.rs`, `libc`, and `bf-tree-sync` from
    `lib/bf-tree-store/BUCK`; wire `lib/bf-tree/BUCK` and re-export
    `FileStore`/`Io`; run `tools/autocargo`.
- **Verification:** `tools/autocargo --check` and
  `tools/buck2 test //lib/bf-tree-store/... //lib/bf-tree-store-file/... //lib/bf-tree/...`.

### `[7/8][bf-tree-store-v2][aligned] replace thread-local BOUNCE with explicit AlignedBuf`

- **Purpose:** Remove permanent per-thread `BOUNCE` buffers from `FileStore`
  and make 4096-byte buffer alignment explicit for `Io::Direct` and future
  `io_uring` transfers.
- **Core changes:**
  - Add `DIRECT_ALIGN` and `AlignedBuf` (`0 unsafe`) in `bf-tree-store`.
  - Remove `thread_local! BOUNCE` from `FileStore` (`check_aligned` under
    `Io::Direct`).
  - Route `LeafMap::write_back` and `LeafMap::discard` through 4 KiB-aligned
    `Scratch` (zero steady-state heap allocations), and use `AlignedBuf` in
    `Tree::open` and `Tree::write_snapshot`.
- **Verification:** `tools/fmt.sh`, `tools/clippy.sh`, and
  `tools/buck2 test //lib/bf-tree-store/... //lib/bf-tree-store-file/... //lib/bf-tree/...`.

### `[8/8][bf-tree-store-v2][docs] refresh leaf-store design doc and finalize plan`

- **Purpose:** Update `docs/design/bf-tree-leaf-store.md` and
  `docs/design/bf-tree-persistence.md` (crate split, `write_batch`, `set_len`,
  `AlignedBuf`, `SUPERBLOCK_BYTES`, `SuperblockCommit.tla` cross-references,
  remove stale `RefBits` node) and finalize Plan 0041.
- **Core changes:** Update design docs, rename `COPY_BYTES` to
  `SUPERBLOCK_BYTES`, add `Modeled by ... in SuperblockCommit.tla` comments,
  and finalize `docs/plans/0041-bf-tree-store-v2.md`.
- **Verification:** Scoped `buck2 uquery` test suite over all affected targets.

## Open questions

None.

## Verification strategy

| Check | Command or procedure | Expected result |
| --- | --- | --- |
| Formatting | `tools/fmt.sh` | Clean |
| Clippy & unsafe allowlist | `tools/clippy.sh` | All targets clean; all `bf-tree-store*` crates stay `0 unsafe` |
| Generated Cargo manifests | `tools/autocargo --check` | Clean |
| Affected Buck2 targets (incl. TLA+) | `tools/buck2 uquery 'kind("rust_library\|rust_test\|go_test\|peppy_tla_test", rdeps(//bin/... + //lib/... + //proto/..., //lib/bf-tree-store: + //lib/bf-tree-store-mem: + //lib/bf-tree-store-file: + //lib/bf-tree-store-sim: + //lib/bf-tree:))' \| xargs tools/buck2 test` | All affected targets + `SuperblockCommit` TLC pass |

## Progress

- [x] Agree on the design and commit stack with the user.
- [x] `[1/8][bf-tree-store-v2][plan] draft store v2 simplification and crate split plan`
- [x] `[2/8][bf-tree-store-v2][spec] model-check dual-superblock commits in TLA+`
- [x] `[3/8][bf-tree-store-v2][trait] group PageStore, add write_batch, align Scratch, and expose shared contract`
- [x] `[4/8][bf-tree-store-v2][sim] extract SimStore into lib/bf-tree-store-sim and drop sim feature variant`
- [x] `[5/8][bf-tree-store-v2][mem] extract MemStore into lib/bf-tree-store-mem`
- [x] `[6/8][bf-tree-store-v2][file] extract FileStore into lib/bf-tree-store-file with set_len and stack AlignedBlock`
- [x] `[7/8][bf-tree-store-v2][aligned] replace thread-local BOUNCE with explicit AlignedBuf`
- [x] `[8/8][bf-tree-store-v2][docs] refresh leaf-store design doc and finalize plan`
- [x] Complete verification and update `docs/design/bf-tree-leaf-store.md`.

## Discoveries and plan changes

- **Replaced hidden `thread_local! BOUNCE` with explicit `AlignedBuf` (`[7/8]`):**
  Removed permanent per-thread bounce buffers from `FileStore` (`Io::Direct`
  now requires 4096-byte-aligned buffers explicitly), added `AlignedBuf` to
  `bf-tree-store` for `Tree::open` and `Tree::write_snapshot`, and routed
  `LeafMap::write_back` and `LeafMap::discard` through `Scratch` (zero
  steady-state heap allocations).

- **Extract `bf-tree-store-sim` before `mem` and `file`:** While
  `bf-tree-store` still carried `feature_variants = { "sim": ... }`, any
  sub-crate depending on `//lib/bf-tree-store:bf-tree-store` created a
  two-version diamond with `//lib/bf-tree-store:bf-tree-store-sim` in
  `bf-tree`'s `sim` and test targets. Extracting `bf-tree-store-sim` first
  (Diff 4) eliminated `feature_variants` from `bf-tree-store` immediately so
  Diffs 5 and 6 built cleanly.
- **Verification outcomes:**
  - `tools/fmt.sh`: clean
  - `tools/clippy.sh`: 48 targets clean (`0 unsafe` across all `bf-tree-store*` crates)
  - `tools/autocargo --check`: 23 files up to date
  - `SuperblockCommit` TLA+ (`//lib/bf-tree-store:superblock-commit-tla`):
    41,541 states generated, 7,012 distinct states, depth 25, 0 errors
  - Scoped `buck2 uquery` affected targets: 22/22 pass (`bf-tree-store` 7/7 + 1
    doctest, `bf-tree-store-mem` 2/2 + 1 doctest, `bf-tree-store-file` 10/10,
    `bf-tree-store-sim` 5/5, `bf-tree` 182/182, `engine` 43/43, `server-raft`
    75/75, `server` 32/32, `lincheck`)
