# 0040: Simplify `bf-tree-mini-page` API, single-jump growth, and layout

**Status:** Complete

**Design references:** [Mini-pages](../design/bf-tree-mini-page.md),
[Shared BF-Tree pages](../design/bf-tree-leaf-nodes.md),
[Circular buffer](../design/bf-tree-circular-buffer.md)

## Goal and scope

After `bf-tree-circular-buffer` v2 and `bf-tree-page` v2, a mini-page no longer
pairs a `Block` with an out-of-band `Box<RefBits>`—it is simply an unfenced
`Page` stored inside a circular-buffer `Block` with clock reference bits in
slot bit 15. `bf-tree-mini-page` (420 non-test LOC across 5 files; 1,051 test
LOC across 6 files) still carries wrappers, an awkward 6-argument `buffer()`
seam, and an inefficient growth loop left over from the earlier design:

1. **Awkward block-lifecycle seam (`buffer()` and `relocate()`):**
   - `bf_tree_mini_page::buffer()` takes 6 arguments (`slot`, `circular_buffer`,
     `leaf`, `classes`, `key`, `state`) and returns a bespoke `BufferError` only
     to be wrapped by `LeafMap::buffer()` (which bounces `take_mini`/`put_mini`).
   - `LeafMap` already owns `circular_buffer`, `classes`, and
     `CachedBlock::Mini(Block)`. Moving `buffer()` and `relocate_mini()` onto
     `LeafMap` eliminates the 6-argument signature, `BufferError`, and
     `take_mini`/`put_mini` bounce, and lets `bf-tree-mini-page` drop both
     `bf-tree-circular-buffer` and `bf-tree-node-id` from its dependencies.
2. **Redundant wrappers and naming drift:**
   - `LeafMut` wraps `Page::merge_batch_in_place` and `Page::merge_batch_split`
     in two 1-line methods; `bf-tree/src/write.rs` constructs
     `LeafMut { base, mini: Some(mini) }` twice even though `mini` is always
     present.
   - `Scan` already filters out `Delete` and `Phantom`, yet yields `RecordRef`
     so both call sites in `bf-tree/src/scan.rs` redundantly re-unwrap
     `record.state.value()`.
   - `InvalidLimits` is the only error type in `bf-tree-*` without an `Error`
     suffix (rename to `SizeClassesError`).
3. **Multi-step growth waste and broken atomicity in `buffer()`:**
   - Growing a small mini-page (e.g., 64 B) for a large record (e.g., 600 B)
     climbs one class at a time (`64 -> 128 -> 256 -> 512 -> 1024`), allocating
     4 blocks, copying 4 times, and leaving 3 dead tombstones in the circular
     buffer.
   - If a mid-climb allocation fails or if the kept records plus the incoming
     record exceed the largest class `M`, the loop mutates the slot to
     intermediate classes before returning full/`NeedsMerge`—violating its
     "nothing changed" contract.
   - A clean record (`Cache`/`Phantom`) whose value exceeds the current class
     grows the mini-page before discovering the key already has a dirty record
     (`SkippedDirty`).
4. **Fragmented files and stale documentation:**
   - Splitting ~300 LOC of pure page-overlay code across 5 source files adds
     boilerplate without clear boundaries.
   - `docs/design/bf-tree-mini-page.md` still references pre-v2 details
     (`backing_leaf`, *"keeps reference bits outside the page"*,
     `Mini::copy_into`, `merge_fits`) and lacks an overlay diagram.

This stack trims `bf-tree-mini-page` to a pure page-overlay crate depending
only on `bf-tree-page` and `thiserror`, moves single-jump atomic `buffer()` and
`relocate_mini()` onto `LeafMap`, consolidates `bf-tree-mini-page` into
`src/lib.rs` and `src/tests/mod.rs`, and refreshes
`docs/design/bf-tree-mini-page.md` with an Excalidraw overlay diagram.

- **In scope:**
  - Consolidate `bf-tree-mini-page` into `src/lib.rs` (~300 LOC, 0 `unsafe`)
    and `src/tests/mod.rs`.
  - Keep symmetric `MiniPage<'a>` and `MiniPageMut<'a>` views (`MiniPage::copy_if`,
    `MiniPage::record_bytes`, `MiniPage::is_clean`, `MiniPageMut::apply`,
    `MiniPageMut::compact`), rename `InvalidLimits` to `SizeClassesError`, drop
    `LeafMut` and `LeafRef`, and tighten `Scan` to yield `(KeyRef<'a>, &'a [u8])`.
  - Move `buffer()` (with single-jump atomic growth) and `relocate_mini()` onto
    `LeafMap` in `bf-tree`, and drop `bf-tree-circular-buffer` and
    `bf-tree-node-id` from `lib/bf-tree-mini-page/BUCK`.
  - Update `bf-tree` call sites and refresh `docs/design/bf-tree-mini-page.md`
    (adding `docs/design/assets/mini-page-overlay.excalidraw.svg`).
- **Out of scope:**
  - Changing `bf-tree-page` or `bf-tree-circular-buffer`.
  - Changing the admission rule (`M = floor64(L - 5K - V - 24)`) or the
    circular-buffer eviction protocol.
  - Adding TLA+ specs for `bf-tree-mini-page` (single-threaded under leaf
    locks; concurrent `ref_bit` reads are Miri-verified in `bf-tree-page`).
  - Extracting `LeafMap` into its own crate (deferred to the `bf-tree` audit).
- **Done when:**
  - `tools/fmt.sh`, `tools/clippy.sh`, `tools/autocargo --check`, and all
    Buck2 test targets affected by `bf-tree-mini-page` and `bf-tree` pass.
  - `LeafMap::buffer()` performs at most 1 allocation and 1 copy per call and
    leaves the leaf's block untouched on full buffer, `NeedsMerge`, and
    `SkippedDirty`.
  - `docs/design/bf-tree-mini-page.md` matches the current design directly.

## Approach

### 1. Pure page-overlay `bf-tree-mini-page` API (`bf-tree-page` only)

```rust
// 1. Size-class ladder
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid mini-page limits: {0}")]
pub struct SizeClassesError(pub &'static str);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeClasses(Vec<usize>);

impl SizeClasses {
    pub fn derive(
        leaf_capacity: usize,
        max_key_len: usize,
        max_value_len: usize,
    ) -> Result<Self, SizeClassesError>;
    pub fn smallest(&self) -> usize;
    pub fn largest(&self) -> usize;
    pub fn next(&self, capacity: usize) -> Option<usize>;
    pub fn smallest_for(&self, record_bytes: usize) -> Option<usize>;
    pub fn contains(&self, capacity: usize) -> bool;
    pub fn as_slice(&self) -> &[usize];
}

// 2. Symmetric shared & mutable mini-page views
#[derive(Clone, Copy, Debug)]
pub struct MiniPage<'a>(&'a Page);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup<'a> {
    Found(&'a [u8]),
    Absent,
    Miss,
}

impl<'a> MiniPage<'a> {
    pub fn from_atomic(bytes: &'a [AtomicU8]) -> Self;
    pub fn record_bytes(key: &[u8], state: RecordState<'_>) -> usize;
    pub fn page(self) -> &'a Page;
    pub fn lookup_marking(self, key: &[u8]) -> Lookup<'a>;
    pub fn dirty(self) -> impl Iterator<Item = RecordRef<'a>> + Clone;
    pub fn is_clean(self) -> bool;
    pub fn copy_if<'d>(
        self,
        dst: &'d mut [u8],
        keep: impl Fn(RecordRef<'_>, bool) -> bool,
    ) -> MiniPageMut<'d>;
}

#[derive(Debug)]
pub struct MiniPageMut<'a>(&'a mut Page);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    Applied,
    SkippedDirty,
}

impl<'a> MiniPageMut<'a> {
    pub fn init(bytes: &'a mut [u8]) -> Self;
    pub fn from_bytes(bytes: &'a mut [u8]) -> Self;
    pub fn as_ref(&self) -> MiniPage<'_>;
    pub fn page(&self) -> &Page;
    pub fn apply(&mut self, key: &[u8], state: RecordState<'_>) -> Result<Apply, PageError>;
    pub fn compact(&mut self) -> usize;
}

// 3. Merged leaf scan
pub fn scan<'a>(
    base: &'a Page,
    mini: Option<MiniPage<'a>>,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> Result<Scan<'a>, PageError>;

pub struct Scan<'a>(...); // Iterator<Item = (KeyRef<'a>, &'a [u8])> + FusedIterator
```

Removed surface:
- `LeafMut` removed (`bf-tree/src/write.rs` calls
  `base.merge_batch_in_place(mini.dirty())` and
  `base.merge_batch_split(right, mini.dirty())` directly).
- `LeafRef` replaced by `scan`, with `Scan` yielding `(KeyRef<'a>, &'a [u8])`
  so `bf-tree/src/scan.rs` drops redundant `record.state.value()` unwraps.
- `buffer()`, `BufferError`, and `MiniPage::{from_block, copy_into}` removed
  from `bf-tree-mini-page` (block allocation, growth, and relocation live on
  `LeafMap`).

### 2. Single-jump atomic `LeafMap::buffer` and `LeafMap::relocate_mini`

```mermaid
flowchart TD
    B[LeafMap::buffer] --> V["validate key non-empty & smallest_for(record)"]
    V --> E{leaf has Mini block?}
    E -->|no| A["alloc first_class, MiniPageMut::init, apply -> Buffered"]
    E -->|yes| T["mini.apply in place"]
    T -->|Applied / SkippedDirty| D[Buffered / SkippedDirty]
    T -->|PageFull and compact > 0| T2["retry mini.apply once -> Buffered"]
    T2 -->|still PageFull| G
    T -->|PageFull / RecordTooLarge| G["clean-over-dirty? -> SkippedDirty"]
    G -->|no| S{"next = classes.next(cap)?"}
    S -->|None: at M| NM[NeedsMerge: block unchanged]
    S -->|Some next| K["sum kept_other + record -> needed"]
    K -->|None: exceeds M| NM
    K -->|Some needed| J["alloc max(next, needed), copy_if (!= key) + apply, replace & free old"]
    J -->|alloc None| F[Ok None: buffer full, block unchanged]
    J -->|ok| D
```

Core growth path on `LeafMap`:

```rust
let kept_other: usize = mini
    .page()
    .iter_marked()
    .filter(|&(existing, marked)| {
        (existing.state.kind().is_dirty() || marked) && existing.key.suffix() != key
    })
    .map(|(existing, _)| MiniPage::record_bytes(existing.key.suffix(), existing.state))
    .sum();
let Some(needed) = self.classes.smallest_for(kept_other + record) else {
    return Ok(Some(WriteOutcome::NeedsMerge));
};

let Some(mut grown) = self
    .circular_buffer
    .alloc(needed.max(next), Kind::Mini, leaf.id)
else {
    return Ok(None);
};
let mut grown_mini = mini.as_ref().copy_if(grown.as_mut(), |existing, marked| {
    (existing.state.kind().is_dirty() || marked) && existing.key.suffix() != key
});
grown_mini
    .apply(key, state)
    .expect("target class fits kept records plus incoming record");
let old = std::mem::replace(block, grown);
leaf.entry.bump();
self.circular_buffer.free(old);
Ok(Some(WriteOutcome::Buffered))
```

Filtering `existing.key.suffix() != key` in `copy_if` avoids copying an
overwritten key's old payload and ensures `grown_mini` has zero dead holes—so
`kept_other + record` is the exact byte usage and `apply` is guaranteed to fit.

### 3. Consolidated file structure

| File | Current LOC | Final LOC | Contents |
| --- | ---: | ---: | --- |
| `src/lib.rs` | 25 (+ 4 files = 420) | ~300 | `SizeClasses`, `SizeClassesError`, `MiniPage`, `Lookup`, `MiniPageMut`, `Apply`, `scan`, `Scan` |
| `src/class.rs`, `mini.rs`, `leaf.rs`, `write.rs` | 395 | *(deleted)* | Consolidated into `src/lib.rs` (write/relocate moved to `LeafMap`) |
| `src/tests/mod.rs` | 13 (+ 5 test files = 1,038) | ~315 | Unit tests (`SizeClasses`, `MiniPage`, `MiniPageMut`, `scan`, admission rule); growth/atomicity tests in `bf-tree/src/tests/overlay.rs` |
| **Total `bf-tree-mini-page`** | **1,471 (11 files)** | **~615 (2 files)** | **1 source file + 1 test file, 0 `unsafe`, depends only on `bf-tree-page`** |

## Decisions and trade-offs

- **Move `buffer()` and `relocate_mini()` onto `LeafMap`:**
  `LeafMap` already owns `circular_buffer`, `classes`, and
  `CachedBlock::Mini(Block)`. Moving them removes the 6-argument `buffer()`
  signature, `BufferError`, and `take_mini`/`put_mini` bounce, and drops both
  `bf-tree-circular-buffer` and `bf-tree-node-id` from `bf-tree-mini-page/BUCK`.
- **Keep symmetric `MiniPage<'a>` and `MiniPageMut<'a>` views:**
  Preserves type safety between unfenced mini-pages and fenced full base pages
  on both read and write paths (`MiniPage::copy_if`, `MiniPage::record_bytes`,
  `MiniPageMut::apply`, `MiniPageMut::compact`), while dropping `LeafMut` and
  `LeafRef`.
- **Keep `bf-tree-page` untouched (no `Page::copy_if`):**
  `iter_marked()` yields sorted keys, so `Page::upsert` inserts at the end with
  0-byte slot shifts; avoiding the ~64 L1 binary searches saves only ~200–300 ns
  on an infrequent growth/relocation path and is not worth widening `Page`'s
  public API.
- **Return `NeedsMerge` immediately when `kept_other + record > M - HEADER_BYTES`:**
  Avoids allocating/copying through intermediate classes only to fail at `M`,
  preserves `NeedsMerge`'s "nothing changed" guarantee, and still satisfies the
  admission proof (`C <= M`).
- **Climb at least one class on growth (`needed.max(next)`) and return `NeedsMerge` at `M`:**
  Bounds relocations before a merge to `O(log M)` and lets `merge_leaf` free
  clean `M`-class mini-pages with zero I/O instead of reallocating them.
- **No TLA+ spec for `bf-tree-mini-page`:**
  Operations run single-threaded under leaf locks; concurrent `ref_bit` reads
  are Miri-verified in `bf-tree-page`. Reserve TLA+ for `bf-tree`'s concurrency
  and eviction protocol.

## Proposed commit stack

### `[1/4][bf-tree-mini-page-v2][plan] draft mini-page v2 simplification plan`

- **Purpose:** Record the design, API, single-jump growth algorithm, and stack
  plan in `docs/plans/0040-bf-tree-mini-page-v2.md`.
- **Core changes:** Add `docs/plans/0040-bf-tree-mini-page-v2.md`.
- **Verification:** Plan review.

### `[2/4][bf-tree-mini-page-v2][api] simplify and consolidate bf-tree-mini-page into lib.rs`

- **Purpose:** Remove `LeafMut` and `LeafRef`, rename `InvalidLimits` to
  `SizeClassesError`, tighten `Scan` to yield `(KeyRef<'a>, &'a [u8])`, and
  consolidate source files into `src/lib.rs` and unit tests into
  `src/tests/mod.rs`.
- **Core changes:**
  - Consolidate `class.rs`, `mini.rs`, `leaf.rs`, `write.rs` into `src/lib.rs`;
    consolidate unit tests into `src/tests/mod.rs`.
  - Update `lib/bf-tree/src/{leaf_map,scan,write,maintain,invariants}.rs`.
- **Verification:** `tools/buck2 test //lib/bf-tree-mini-page/... //lib/bf-tree/...`.

### `[3/4][bf-tree-mini-page-v2][write] move single-jump buffer and relocate onto LeafMap`

- **Purpose:** Eliminate the 6-argument `buffer()` / `BufferError` /
  `take_mini`+`put_mini` bounce, make `bf-tree-mini-page` depend only on
  `bf-tree-page` + `thiserror`, keep symmetric `MiniPage` / `MiniPageMut` views
  (`MiniPage::copy_if`, `MiniPage::record_bytes`, `MiniPageMut::apply`,
  `MiniPageMut::compact`), and perform single-jump atomic growth on `LeafMap`.
- **Core changes:**
  - Move single-jump `buffer()` and `relocate_mini()` onto `LeafMap` directly
    over `CachedBlock::Mini(block)`.
  - Drop `bf-tree-circular-buffer` and `bf-tree-node-id` from
    `lib/bf-tree-mini-page/BUCK` and regenerate `Cargo.toml` with
    `tools/autocargo`.
  - Add `buffer_single_jump_growth_and_atomicity` in
    `lib/bf-tree/src/tests/overlay.rs`.
- **Verification:** `tools/autocargo --check`, `tools/clippy.sh`, and
  `tools/buck2 test //lib/bf-tree-mini-page/... //lib/bf-tree/...`.

### `[4/4][bf-tree-mini-page-v2][docs] refresh mini-page design doc and finalize plan`

- **Purpose:** Sync `docs/design/bf-tree-mini-page.md` with the current design,
  add `docs/design/assets/mini-page-overlay.excalidraw.svg`, and record
  verification outcomes in Plan 0040.
- **Core changes:**
  - Update `docs/design/bf-tree-mini-page.md` and add
    `docs/design/assets/mini-page-overlay.excalidraw.svg`.
  - Mark Plan 0040 Complete with verification results.
- **Verification:** Scoped `buck2 uquery` test suite over affected targets.

## Open questions

None. Stacked directly on `bf-tree-page-v2`.

## Verification strategy

| Check | Command or procedure | Expected result |
| --- | --- | --- |
| Formatting | `tools/fmt.sh` | Clean |
| Clippy & unsafe allowlist | `tools/clippy.sh` | All targets clean; `bf-tree-mini-page` stays `0 unsafe` |
| Generated Cargo manifests | `tools/autocargo --check` | Clean |
| Affected Buck2 targets | `tools/buck2 uquery 'kind("rust_library\|rust_test\|go_test\|peppy_tla_test", rdeps(//bin/... + //lib/... + //proto/..., //lib/bf-tree-mini-page: + //lib/bf-tree:))' \| xargs tools/buck2 test` | All affected targets pass |

## Progress

- [x] Agree on the design and commit stack with the user.
- [x] `[1/4][bf-tree-mini-page-v2][plan] draft mini-page v2 simplification plan`
- [x] `[2/4][bf-tree-mini-page-v2][api] simplify and consolidate bf-tree-mini-page into lib.rs`
- [x] `[3/4][bf-tree-mini-page-v2][write] move single-jump buffer and relocate onto LeafMap`
- [x] `[4/4][bf-tree-mini-page-v2][docs] refresh mini-page design doc and finalize plan`
- [x] Complete verification and update `docs/design/bf-tree-mini-page.md`.

## Discoveries and plan changes

- **Verification outcomes:**
  - `tools/fmt.sh`: clean
  - `tools/clippy.sh`: 43 targets clean (`bf-tree-mini-page` remains `0 unsafe`)
  - `tools/autocargo --check`: 20 files up to date
  - `tools/buck2 uquery` affected targets (`bf-tree-mini-page`, `bf-tree`,
    `engine`, `server-raft`, `server`, `lincheck`): all pass (9/9 + 1 doctest
    in `bf-tree-mini-page`, 182/182 in `bf-tree`)
