# 0039: Simplify `bf-tree-page` layout, API, in-slot `ref_bit`, and module structure

**Status:** Complete

**Design references:** [Shared BF-Tree pages](../design/bf-tree-leaf-nodes.md),
[Mini-pages](../design/bf-tree-mini-page.md),
[Build system](../design/build-system.md)

## Goal and scope

`bf-tree-page` is 1,950 non-test LOC split across 11 small source files and
4,109 LOC across 12 test files, with ~35 public methods on `Page`—many of
which are test-only, redundant, or duplicate work across call sites. Its
header, slot, and mini-page layering also carry three structural inefficiencies:

1. **Untracked `Box<RefBits>` heap allocations:** Because `Page` wraps plain
   `[u8]`, mini-page clock reference bits live outside the slab in a 64-byte
   `Box<RefBits>` (`[AtomicU64; 8]`) per active mini-page—up to ~100% extra
   untracked heap memory for a circular buffer full of 64-byte mini-pages,
   plus `malloc`/`free` on every mini-page lifecycle change, 8 bytes in every
   `LeafEntry`, and 512-bit shifts on every insert.
2. **Dead/zombie header and slot fields:** `Header::backing_leaf: U64` (bytes
   `8..16`) is never read at runtime by `bf-tree` (`LeafMap` and
   `CircularBuffer`'s `BlockHeader` already hold the owner `LeafId`),
   `build_output` copies stale CRCs, and `Delete` retains dead old value bytes
   that `compact()` keeps copying instead of reclaiming.
3. **API and call-path bloat:** Point reads have 4 separate methods (`get`,
   `get_routed`, `find_index`, `record_at`), `MiniPage::apply` does 2 binary
   searches per write, `Tree::merge_leaf` runs `check_batch` + sizing twice via
   `merge_batch_fits`, and `check_batch`/`build_output`/`MiniPage::copy_into`
   allocate a `Vec<u8>` per record.

This stack moves `ref_bit` back into Slot bit 15 via `Page([AtomicU8])` (100%
sound under Rust's `UnsafeCell` rules and verified under Miri), cleans up the
header and slot layout with explicit zero-validated fields ready for future
native MVCC, trims `Page`'s public API and allocations, deletes `RefBits`
across `bf-tree-mini-page` and `bf-tree`, and consolidates `bf-tree-page` into
5 source files and 5 test files.

- **In scope:**
  - `CircularBuffer::Block::as_atomic_bytes(&self) -> &[AtomicU8]`.
  - `Page([AtomicU8])` with narrow, Miri-verified `unsafe` confined to one
    module (`src/layout.rs`) and `lib/bf-tree-page` added to
    `tools/check-unsafe` and `.github/workflows/ci.yaml` Miri checks.
  - Move `ref_bit` into Slot bit 15 (`AtomicU8` on slot byte 5), delete
    `RefBits` and `Mini { block, refs }` from `bf-tree-mini-page`, and shrink
    `LeafEntry` in `bf-tree` by removing `refs: Option<Box<RefBits>>`.
  - Header & slot cleanup: replace `backing_leaf: U64` with zero-validated
    `reserved: U64` (`8..16`), clear `crc = 0` on split/merge rebuilds, and
    clear `value_len = 0` on `Delete` (enforced by `Page::validate` for
    `Delete` and `Phantom`).
  - API & call-path cleanup: collapse `get` + `get_routed` + `find_index` +
    `record_at` -> `get` + `get_marking`; collapse `try_insert` +
    `try_insert_record` + `try_upsert` + `upsert_indexed` -> `upsert` +
    `upsert_if` (accepting `impl Into<KeyRef<'_>>`) and drop
    `PageError::DuplicateKey`; combine `set_leaf` + `set_write_seq` + `seal`
    -> `seal(leaf: LeafId, write_seq: u64)`; fold `reclaimable_bytes` into
    `compact()` early-return; remove `merge_batch_fits` (`LeafMut::merge_fits`)
    and test-only CRC wrappers; make `check_key`, `free_bytes`, and
    `record_size` crate-private; accept `KeyRef<'_>` directly in `check_batch`.
  - Consolidate `bf-tree-page/src/` from 11 files to 5 and `src/tests/` from
    12 files (4,109 LOC) to 5 focused files (~1,500 LOC), including a
    multi-threaded `get_marking` test verified under Miri.
  - Rewrite `docs/design/bf-tree-leaf-nodes.md` (and update
    `docs/design/bf-tree-mini-page.md`, `bf-tree-leaf-store.md`,
    `build-system.md`) in the concise diagram-first style with an
    `.excalidraw.svg` layout diagram.
- **Out of scope:**
  - Changing `HEADER_BYTES = 32`, `SLOT_BYTES = 8`, or the 64..=4096 page
    capacity ladder (so `SizeClasses` admission math is unchanged).
  - Implementing MVCC itself (deferred to its own stack).
  - Adding a TLA+ spec for `bf-tree-page` (see Decisions: sequential byte
    layout is verified by the differential oracle + Miri, not TLC).
- **Done when:**
  - `RefBits` is deleted; mini-pages perform zero heap allocations outside
    `CircularBuffer::new`.
  - `bf-tree-page` has 5 source files and 5 test files, passes all unit,
    model, corruption, and Miri tests (including multi-threaded `get_marking`).
  - All workspace checks (`AGENTS.md`) pass, including Miri on both
    `bf-tree-circular-buffer` and `bf-tree-page`.

## Approach

### 1. Header (32 B) and Slot (8 B) layout

```text
Header (32 B, little-endian, alignment 1):
┌─────┬─────┬─────┬─────┬──────────────────┬──────────────────┬─────────┬─────────┐
│0..2 │2..4 │4..6 │6..8 │ 8..16            │ 16..24           │ 24..28  │ 28..32  │
│cnt/ │cap  │rem  │pfx  │ reserved: U64    │ write_seq: U64   │ leaf:   │ crc:    │
│flags│     │     │len  │ (always 0)       │ (base page seq)  │ U32     │ U32     │
└─────┴─────┴─────┴─────┴──────────────────┴──────────────────┴─────────┴─────────┘
  ▲ bits 12..14 = 0 (reserved); bit 15 = HAS_FENCES

Slot (8 B, little-endian, alignment 1):
┌─────┬────────────────────────┬───────────────────────────────┬───────────┐
│0..2 │ 2..4                   │ 4..6                          │ 6..8      │
│off  │ kind[2] | key_len[14]  │ ref_bit[1] | value_len[15]    │ preview[2]│
└─────┴────────────────────────┴───────────────────────────────┴───────────┘
                                 ▲ byte 5 bit 7: AtomicU8 `ref_bit`
                                   (`value_len == 0` on Delete/Phantom)
```

- **`reserved: U64` (`8..16`):** Replaces dead `backing_leaf: U64`. Validated
  `== 0` by `Page::validate` (keeps the 32-byte header intact and leaves 8
  clean bytes available for future MVCC metadata).
- **Slot `ref_and_value_len` (`4..6`):** Bit 15 (bit 7 of byte 5) is the
  clock `ref_bit` on mini-pages. On fenced base pages, `get_marking` is never
  called and `Page::validate` requires `ref_bit == 0`.
- **Zero `value_len` on `Delete`:** Updating an existing record to
  `RecordState::Delete` sets `value_len = 0`, making the old value bytes
  immediately reclaimable by `compact()`. `Page::validate` enforces
  `value_len == 0` on both `Delete` and `Phantom`.
- **Clear `crc = 0` on rebuilds:** `build_output` leaves `crc = 0` instead of
  copying the parent's stale checksum.

### 2. Sound `Page([AtomicU8])` and unsafe boundary

Leaves use a real per-leaf `RwLock<LeafEntry>`: writers hold `&mut Page`
(exclusive X lock), and readers hold `&Page` (shared S lock). While `&Page` is
shared, the **only** byte ever mutated is bit 7 of slot byte 5 (`ref_bit`,
idempotent `0 -> 1` via `Relaxed` load + `fetch_or(0x80)`).

```rust
// lib/bf-tree-circular-buffer/src/block.rs (already allowlisted + Miri):
impl Block {
    pub fn as_atomic_bytes(&self) -> &[AtomicU8] { ... } // directly from NonNull<u8>
}

// lib/bf-tree-page/src/layout.rs (only unsafe module in bf-tree-page):
#[repr(transparent)]
pub struct Page([AtomicU8]);

impl Page {
    /// Safe conversion from `&mut [u8]` using `AtomicU8::from_mut_slice`.
    pub fn from_bytes_mut(bytes: &mut [u8]) -> Result<&mut Self, PageError>;
    /// Safe conversion from `&[AtomicU8]` (e.g. `Block::as_atomic_bytes()`).
    pub fn from_atomic(bytes: &[AtomicU8]) -> Result<&Self, PageError>;
    /// Safe exclusive view as plain bytes via `AtomicU8::get_mut_slice`.
    pub fn as_bytes_mut(&mut self) -> &mut [u8];

    /// Read-only payload slice in `[gap_end..capacity)`.
    /// Never aliases slot byte 5 (the only byte ever mutated under `&Page`).
    pub(super) fn payload_bytes(&self, range: Range<usize>) -> &[u8];
}
```

**Why no safe design meets the need (`AGENTS.md` unsafe rule):**
- Keeping `&Page` over plain `&[u8]` forbids mutating Slot bit 15 under a
  shared lock (UB without `UnsafeCell`), forcing a separate heap-allocated
  `Box<RefBits>` (~80 B per mini-page, breaking `circular_buffer_bytes` memory
  bounding).
- Wrapping `[AtomicU8]` makes concurrent `ref_bit` updates 100% sound under
  Rust's memory model, LLVM `noalias`, and Miri.
- All `unsafe` in `bf-tree-page` is confined to `layout.rs` (~25 lines:
  `#[repr(transparent)]` slice casts and disjoint `&[AtomicU8]` -> `&[u8]`
  reads over the immutable header `[0..32)` and payload `[gap_end..capacity)`
  regions, never covering the slot directory). Every `unsafe` block carries a
  `// SAFETY:` comment and is verified under Miri, including multi-threaded
  concurrent `get_marking` + payload reads.

*(Note: `Page::validate` and `Page::check_header` validate `&mut [u8]` via
`AtomicU8::from_mut_slice` — or `&[u8]` via `validate_bytes(&[u8]) -> Result<(), PageError>`
for read-only callers if needed. Every production caller in `open.rs` and
`leaf_map.rs` already holds `&mut [u8]` or `Block`.)*

### 3. Simplified `Page` API (~35 public methods -> 20)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpsertOutcome {
    Inserted,
    Replaced,
    Skipped,
}

impl Page {
    // Lifecycle & viewing
    pub fn init(bytes: &mut [u8]) -> Result<&mut Self, PageError>;
    pub fn init_with_fences<'b>(bytes: &'b mut [u8], fences: Fences<&[u8]>) -> Result<&'b mut Self, PageError>;
    pub fn from_bytes_mut(bytes: &mut [u8]) -> &mut Self;
    pub fn from_atomic(bytes: &[AtomicU8]) -> &Self;
    pub fn check_capacity(capacity: usize) -> Result<(), PageError>;
    pub fn fences(&self) -> Option<Fences<KeyRef<'_>>>;

    // Metadata & persistence
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn capacity(&self) -> usize;
    pub fn leaf(&self) -> Option<LeafId>;
    pub fn seal(&mut self, leaf: LeafId, write_seq: u64) -> Result<(), PageError>;

    // Reads (no defensive fence check; out-of-range/empty keys return None)
    pub fn get(&self, key: &[u8]) -> Option<RecordRef<'_>>;
    pub fn get_marking(&self, key: &[u8]) -> Option<RecordRef<'_>>;
    pub fn iter(&self) -> Iter<'_>;
    pub fn iter_marked(&self) -> impl Iterator<Item = (RecordRef<'_>, bool)> + '_;
    pub fn range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<Iter<'_>, PageError>;

    // Writes & maintenance
    pub fn upsert<'k>(&mut self, key: impl Into<KeyRef<'k>>, state: RecordState<'_>) -> Result<UpsertOutcome, PageError>;
    pub fn upsert_if<'k>(
        &mut self,
        key: impl Into<KeyRef<'k>>,
        state: RecordState<'_>,
        should_replace: impl FnOnce(RecordKind) -> bool,
    ) -> Result<UpsertOutcome, PageError>;
    pub fn remove(&mut self, key: &[u8]) -> Result<bool, PageError>;
    pub fn compact(&mut self) -> usize; // early-returns 0 when no holes exist

    // Batch merge & split
    pub fn merge_batch_in_place<'b>(&mut self, batch: impl Iterator<Item = RecordRef<'b>> + Clone) -> Result<(), PageError>;
    pub fn merge_batch_split<'r, 'b>(&mut self, right: &'r mut [u8], batch: impl Iterator<Item = RecordRef<'b>> + Clone) -> Result<LeafSplit<'r>, PageError>;

    // Validation
    pub fn validate(bytes: &[AtomicU8]) -> Result<&Self, PageError>;
    pub fn check_header(bytes: &mut [u8], capacity: usize) -> Result<&mut Self, PageError>;
}
```

Call-path simplifications across crates:
- **`MiniPage` (`bf-tree-mini-page`):** Deletes `RefBits`, `refs.rs`,
  `tests/refs.rs`, and `Mini { block, refs }`! `MiniPage` is simply
  `#[repr(transparent)] pub struct MiniPage(Page)` viewed directly from
  `block.as_atomic_bytes()` / `block.as_mut()`.
  - `MiniPage::lookup_marking` calls `self.0.get_marking(key)` (1 call).
  - `MiniPage::apply` calls `self.0.upsert_if(...)` (1 binary search instead of 2).
  - `MiniPage::copy_into` iterates `self.0.iter_marked()` and passes `record.key`
    (`KeyRef`) directly to `upsert` (0 heap allocations).
- **`LeafEntry` (`bf-tree`):** Replaces `block: Option<Block>` +
  `refs: Option<Box<RefBits>>` + `dirty: bool` with a single
  `cached: Option<CachedBlock>` (`enum CachedBlock { Mini(Block), Full { block: Block, dirty: bool } }`),
  shrinking `LeafEntry` by 8 bytes and making invalid `Full + refs` states
  unrepresentable.
- **`Tree::merge_leaf` (`bf-tree`):** Calls `merge.merge_in_place()` directly
  and falls back to `split_leaf` on `Err(PageError::PageFull)` (drops
  `merge_batch_fits` / `LeafMut::merge_fits` and double `check_batch`).

### 4. Consolidated file structure

```text
Source (11 files -> 5 files):
  lib/bf-tree-page/src/layout.rs    Page([AtomicU8]), Header (32 B), Slot (8 B), Record*, Fence*
  lib/bf-tree-page/src/key.rs       KeyRef, cmp_short, padded_word
  lib/bf-tree-page/src/lib.rs       PageError, UpsertOutcome, Iter, init/fences/reads/writes/compact/seal
  lib/bf-tree-page/src/merge.rs     Merge<A, B>, LeafSplit, merge_batch_in_place/split, choose_split
  lib/bf-tree-page/src/validate.rs  validate, check_header, verify_stored_checksum, raw_header_stamps

Tests (12 files / 4,109 LOC -> 5 files / ~1,500 LOC):
  lib/bf-tree-page/src/tests/mod.rs          shared helpers
  lib/bf-tree-page/src/tests/unit.rs         capacities, alignment, CRC, stamps, golden bytes, KeyRef, ref_bit + threaded Miri
  lib/bf-tree-page/src/tests/merge_split.rs  merge/split edge cases, CannotSplit, randomized split calculator
  lib/bf-tree-page/src/tests/validate.rs     every targeted corruption check + fuzzing + check_header
  lib/bf-tree-page/src/tests/model.rs        differential oracle (BTreeMap + physical model + validate)
```

## Decisions and trade-offs

- **No TLA+ for `bf-tree-page`:** Purely sequential byte layout is better
  verified by `tests/model.rs` (differential oracle on real bytes) +
  `tests/validate.rs` + Miri. Reserve TLA+ for concurrent protocols (OLC,
  eviction/checkpoint races, MVCC visibility/GC).
- **`Page([AtomicU8])` + Slot bit 15 `ref_bit`:** Eliminates ~80 B/mini-page
  of untracked heap (`Box<RefBits>`), 8 B/leaf in `LeafMap`, 512-bit insert
  shifts, and 3 `Page` methods (`find_index`, `record_at`, `upsert_indexed`),
  while keeping `unsafe` narrow (~25 lines in `layout.rs`), sound under
  `UnsafeCell`, and Miri-verified.
- **Drop `backing_leaf` -> `reserved: U64` (`8..16`):** Reclaims 8 unused
  bytes in every header for future native MVCC (`max_ts`) without changing
  `HEADER_BYTES = 32` or `SizeClasses` admission math.
- **Zero `value_len` on `Delete`:** Lets `compact()` reclaim deleted value
  bytes immediately, simplifies `upsert`/`compact`, and lets `validate()`
  enforce `value_len == 0` on `Delete` and `Phantom`.
- **Single `Page::get` (no fence check on read):** `search` safely returns
  `None` for empty/out-of-range keys without decoding fences; writes still
  enforce `check_key`.

## Proposed commit stack

### `[1/11][bf-tree-page-v2][plan] draft page v2 simplification plan`

- **Purpose:** Record the `Page([AtomicU8])` safety argument, cleaned-up
  header/slot layout, API reduction, and commit stack before code changes.
- **Core changes:** Add `docs/plans/0039-bf-tree-page-v2.md`.
- **Verification:** Review and user approval (including `tools/check-unsafe`
  allowlist approval for `lib/bf-tree-page`).

### `[2/11][bf-tree-page-v2][header] replace backing_leaf with reserved field and zero Delete value_len`

- **Purpose:** Clean up header and slot fields before introducing atomic
  `ref_bit`.
- **Core changes:**
  - Replace `Header::backing_leaf: U64` with zero-validated `reserved: U64`;
    clear `crc = 0` on rebuilds; set `value_len = 0` on `Delete` and enforce
    `value_len == 0` on `Delete`/`Phantom` in `validate()`.
  - Drop `backing_leaf` from `MiniPage::init` and `Mini::new`.
- **Verification:** `tools/buck2 test //lib/bf-tree-page/... //lib/bf-tree-mini-page/... //lib/bf-tree/...`

### `[3/11][bf-tree-page-v2][mini-view] wrap Page in MiniPage<'a>/MiniPageMut<'a> and CachedBlock`

- **Purpose:** Decouple `bf-tree-mini-page` from `Page`'s `zerocopy` traits
  and collapse `LeafEntry`'s `block`/`refs`/`dirty` fields into `CachedBlock`
  before changing `Page`'s backing storage.
- **Core changes:**
  - Replace `#[repr(C)] struct MiniPage(Page)` with `MiniPage<'a>(&'a Page)`
    and `MiniPageMut<'a>(&'a mut Page)`.
  - Replace `LeafEntry.{block, refs, dirty}` with `enum CachedBlock`.
- **Verification:** `tools/buck2 test //lib/bf-tree-mini-page/... //lib/bf-tree/...`

### `[4/11][bf-tree-page-v2][atomic] back Page with [AtomicU8] and add Block::as_atomic_bytes`

- **Purpose:** Introduce the `#[repr(transparent)] pub struct Page([AtomicU8])`
  backing representation and Miri CI check in isolation before adding atomic
  slot writes.
- **Core changes:**
  - `tools/check-unsafe` & `.github/workflows/ci.yaml`: allow `lib/bf-tree-page`
    and add `bf-tree-page-unittest[miri]` to CI.
  - `lib/bf-tree-circular-buffer/src/block.rs`: add `Block::as_atomic_bytes`.
  - `lib/bf-tree-page`: convert `Page` to `#[repr(transparent)] pub struct Page([AtomicU8])`
    with narrow `unsafe` in `layout.rs`; drop `zerocopy` from `bf-tree-mini-page`.
- **Verification:**
  - `tools/clippy.sh`
  - `tools/buck2 test //lib/bf-tree-circular-buffer/... //lib/bf-tree-page/... //lib/bf-tree-mini-page/... //lib/bf-tree/...`
  - `tools/buck2 test @build/mode/miri '//lib/bf-tree-page:bf-tree-page-unittest[miri]'`

### `[5/11][bf-tree-page-v2][ref-bit] store clock ref_bit in Slot bit 15 via atomic byte loads`

- **Purpose:** Add concurrent slot bit 15 reference-bit updates inside
  `bf-tree-page` and verify them under Miri.
- **Core changes:**
  - `lib/bf-tree-page`: rename `RESERVED_BIT` -> `REF_BIT`, add `get_marking`
    and `iter_marked`, allow `ref_bit` on unfenced mini-pages and reject on
    fenced base pages, and add threaded `concurrent_get_marking_is_data_race_free`.
- **Verification:** `tools/buck2 test //lib/bf-tree-page/...` + Miri.

### `[6/11][bf-tree-page-v2][drop-refs] drop RefBits and Mini using Page::get_marking and iter_marked`

- **Purpose:** Eliminate untracked `Box<RefBits>` heap allocations, 512-bit
  insert shifts, and `Mini { block, refs }`.
- **Core changes:**
  - `lib/bf-tree-mini-page`: delete `refs.rs`, `tests/refs.rs`, and `Mini`;
    wire `MiniPage::lookup_marking` and `copy_into` to `Page::get_marking` and
    `Page::iter_marked`; change `buffer()` to `&mut Option<Block>`.
  - `lib/bf-tree`: store `Block` directly in `CachedBlock::Mini(Block)`.
- **Verification:** `tools/clippy.sh && tools/buck2 test //lib/bf-tree-mini-page/... //lib/bf-tree/...`

### `[7/11][bf-tree-page-v2][api] simplify Page read, write, merge, seal, and compact surface`

- **Purpose:** Cut redundant public methods and eliminate double binary search
  and double batch checks.
- **Core changes:**
  - Collapse `get` + `get_routed` + `find_index` + `record_at` -> `get` +
    `get_marking`.
  - Collapse `try_insert` + `try_insert_record` + `try_upsert` +
    `upsert_indexed` -> `upsert` + `upsert_if` returning
    `UpsertOutcome::{Inserted, Replaced, Skipped}`; remove
    `PageError::DuplicateKey`.
  - Combine `set_leaf` + `set_write_seq` + `seal` -> `seal(leaf: LeafId, write_seq: u64)`.
  - Make `compact()` early-return `0` on zero holes and remove public
    `reclaimable_bytes()`.
  - Remove `merge_batch_fits` (`LeafMut::merge_fits`) and test-only CRC
    wrappers; make `check_key`, `free_bytes`, and `record_size` `pub(crate)`.
  - Update `MiniPageMut::apply` (1 binary search) and `Tree::merge_leaf` (try
    `merge_in_place`, split on `PageFull`).
- **Verification:** `tools/buck2 test //lib/bf-tree-page/... //lib/bf-tree-mini-page/... //lib/bf-tree/...` + Miri.

### `[8/11][bf-tree-page-v2][alloc] avoid KeyRef allocations in check_batch, rebuilds, and copy_into`

- **Purpose:** Eliminate per-record `Vec<u8>` allocations in `check_batch`,
  `build_output`, and `MiniPage::copy_into` while keeping public writes on `&[u8]`.
- **Core changes:**
  - Keep public `Page::upsert` / `Page::upsert_if` on `key: &[u8]` and add
    crate-internal `O(1)` `Page::push_record(RecordRef<'_>)` for `build_output`
    (making merge/split rebuilds `O(n)` instead of `O(n log n)`).
  - Zero-alloc `check_batch` comparing `KeyRef` directly without `key.clone()`.
  - Pass `record.key.suffix()` directly in `MiniPage::copy_into` (mini-pages
    are unfenced).
- **Verification:** `tools/buck2 test //lib/bf-tree-page/... //lib/bf-tree-mini-page/... //lib/bf-tree/...` + Miri.

### `[9/11][bf-tree-page-v2][layout] consolidate src modules from 11 files to 5`

- **Purpose:** Group cohesive page code into 5 readable files (`layout.rs`,
  `key.rs`, `lib.rs`, `merge.rs`, `validate.rs`) and put `Merge`/`Fence`
  helpers in their natural modules.
- **Core changes:** Mechanical consolidation of `lib/bf-tree-page/src/*.rs`.
- **Verification:** `tools/clippy.sh && tools/buck2 test //lib/bf-tree-page/...` + Miri.

### `[10/11][bf-tree-page-v2][tests] consolidate and trim redundant unit tests`

- **Purpose:** Consolidate 12 test files (4,109 LOC) into 5 focused files
  (`mod.rs`, `unit.rs`, `merge_split.rs`, `validate.rs`, `model.rs`), dropping
  scenarios already exhaustively covered by `tests/model.rs`.
- **Core changes:** Reorganize `lib/bf-tree-page/src/tests/`.
- **Verification:** `tools/buck2 test //lib/bf-tree-page/...` + Miri.

### `[11/11][bf-tree-page-v2][docs] streamline page design docs and finalize plan`

- **Purpose:** Rewrite `docs/design/bf-tree-leaf-nodes.md` (and update
  `bf-tree-mini-page.md`, `bf-tree-leaf-store.md`, `build-system.md`) in the
  concise diagram-first style with an `.excalidraw.svg` layout diagram, and
  mark Plan 0039 Complete.
- **Core changes:** Update design docs, add
  `docs/design/assets/leaf-node-layout.excalidraw.svg`, finalize Plan 0039.
- **Verification:** Full repo verification suite (`AGENTS.md`) + Miri on
  `bf-tree-circular-buffer` and `bf-tree-page`.

## Open questions

None.

## Verification strategy

| Check | Command or procedure | Expected result | Outcome |
| --- | --- | --- | --- |
| Formatting | `tools/fmt.sh` | Clean | Pass |
| Lints & unsafe allowlist | `tools/clippy.sh` | Clean; only `bf-tree-circular-buffer` and `bf-tree-page` allow `unsafe_code` | Pass (`clippy: 43 targets clean`) |
| Buck2 tests | `tools/buck2 test //bin/... //lib/... //proto/...` | All pass | Pass (48 targets including both TLC specs; `bf-tree-page` 29/29 + 2 doctests, `bf-tree-mini-page` 20/20, `bf-tree` 181/181; `server-unittest` and `lincheck-test` hit election timeouts under 48-target CPU load and both passed on re-run) |
| Miri (unsafe & threading) | `tools/buck2 test @build/mode/miri '//lib/bf-tree-circular-buffer:bf-tree-circular-buffer-unittest[miri]' '//lib/bf-tree-page:bf-tree-page-unittest[miri]'` | All pass, including multi-threaded `get_marking` | Pass (`bf-tree-circular-buffer` 11/11; `bf-tree-page` 28/28 including `concurrent_get_marking_is_data_race_free`) |
| Build & generated files | `tools/autocargo --check && tools/gobuckify-remote --check && tools/gen-proto --check` | Clean | Pass (`autocargo` 20 files, `gobuckify-remote` 14 modules / 133 packages, `gen-proto`) |
| Cargo & Go checks | `cargo test --workspace --locked && go vet ./... && go test ./...` | All pass | Pass |

## Progress

- [x] Agree on the design and commit stack with the user.
- [x] `[1/11][bf-tree-page-v2][plan] draft page v2 simplification plan`
- [x] `[2/11][bf-tree-page-v2][header] replace backing_leaf with reserved field and zero Delete value_len`
- [x] `[3/11][bf-tree-page-v2][mini-view] wrap Page in MiniPage<'a>/MiniPageMut<'a> and CachedBlock`
- [x] `[4/11][bf-tree-page-v2][atomic] back Page with [AtomicU8] and add Block::as_atomic_bytes`
- [x] `[5/11][bf-tree-page-v2][ref-bit] store clock ref_bit in Slot bit 15 via atomic byte loads`
- [x] `[6/11][bf-tree-page-v2][drop-refs] drop RefBits and Mini using Page::get_marking and iter_marked`
- [x] `[7/11][bf-tree-page-v2][api] simplify Page read, write, merge, seal, and compact surface`
- [x] `[8/11][bf-tree-page-v2][alloc] avoid KeyRef allocations in check_batch, rebuilds, and copy_into`
- [x] `[9/11][bf-tree-page-v2][layout] consolidate src modules from 11 files to 5`
- [x] `[10/11][bf-tree-page-v2][tests] consolidate and trim redundant unit tests`
- [x] `[11/11][bf-tree-page-v2][docs] streamline page design docs and finalize plan`
- [x] Complete stack-wide verification and design-document updates.

## Discoveries and plan changes

- **Split atomic `ref_bit` work into 4 diffs (`[3/11]`–`[6/11]`):** Separating
  `MiniPage<'a>`/`CachedBlock` prep (`[3/11]`), the `Page([AtomicU8])`
  representation + Miri CI check (`[4/11]`), `Slot` bit 15 `ref_bit` inside
  `bf-tree-page` (`[5/11]`), and `RefBits`/`Mini` deletion (`[6/11]`) kept each
  substantive change isolated and reviewable.
- **Public write boundary stays `&[u8]` (`KeyRef` is read-side / internal only):**
  Public `Page::init_with_fences`, `upsert`, `upsert_if`, and `remove` all take
  `&[u8]`. Internal `init_fenced` and `O(1)` `push_record` handle zero-alloc
  `KeyRef` rebuilds inside `merge.rs` (also removing fence `Vec<u8>` allocations
  and `KeyRef::strip_prefix`, and cutting redundant `.nth()`/`.skip()` passes in
  `split_images` by having `choose_split` return `(index, KeyRef)`).
- **Tighter API & codegen refinements from audit:**
  - Removed test-only `Page::copy_to_vec`, `write_seq`, `compare_suffix`,
    `as_mut_bytes`, and `slots` from production modules; moved `as_bytes` to
    `tests/mod.rs`.
  - Generalized `Merge`'s `Iterator`/`FusedIterator` over `'b: 'a` and deleted
    `RecordRef::shorten`.
  - Added named `IterMarked<'p>` alongside `Iter<'p>`.
  - Switched `Page::search` to stdlib branchless `binary_search_by` over
    `slice::as_chunks::<8>()` (zero in-loop bounds checks).
  - Replaced `padded_word` (which emitted 2 `memcpy` calls at `-O3`) with an
    inline 6-instruction byte loop in `cmp_short`.
  - Deduplicated header checks in `validate.rs` (`check_header_common`),
    switched to `is_sorted_by` and `windows(2)`, and moved `checksum` into
    `validate.rs`.
- **`bf-tree-mini-page` dropped `zerocopy` and `Mini` completely:** Backing
  `MiniPage<'a>(&'a Page)` / `MiniPageMut<'a>(&'a mut Page)` over
  `Block::as_atomic_bytes()` / `block.as_mut()` kept `bf-tree-mini-page` 100%
  safe with zero `unsafe`, removed `zerocopy` from its `BUCK` deps, and let
  `bf-tree-mini-page::buffer` operate directly on `&mut Option<Block>`.
- **`Page::seal(leaf: LeafId, write_seq: u64)`:** Taking a non-optional
  `LeafId` made sealing an unstamped page unrepresentable; `bf-tree` added
  `//third-party/rust:crc32c` to `test_deps` so raw corruption tests in
  `damage.rs` and `torn.rs` can re-CRC tampered raw buffers directly.
- **Line-count reduction:** `lib/bf-tree-page` shrank from 23 files (6,059
  LOC) to 10 files (4,056 LOC: 5 source files, 5 test files), and
  `docs/design/bf-tree-leaf-nodes.md` shrank from 610 lines to ~145 lines with an
  embedded-scene Excalidraw layout diagram.
