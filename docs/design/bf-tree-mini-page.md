# Mini-pages

A BF-Tree leaf is a durable **base page** plus at most one in-memory
**mini-page** (BF-Tree paper, §§3.1, 5). The mini-page buffers writes and
caches records for that leaf. The crate `bf-tree-mini-page` provides the pure
page-overlay primitives (`SizeClasses`, `MiniPage`, `MiniPageMut`, `scan`) on
top of `bf-tree-leaf-node` alone, while `LeafFrames` in `bf-tree` owns the
`CircularBuffer` block lifecycle (`buffer` and `relocate_mini`).

```text
inner nodes  -->  LeafId  -->  logical leaf = base page + (0 or 1) mini-page
```

![Mini-page overlay over durable base page](assets/mini-page-overlay.excalidraw.svg)

## Roles and records

Both roles use the [shared page format](bf-tree-leaf-nodes.md).

| Role | Fences | Record kinds | Capacity |
| --- | --- | --- | --- |
| Base page | Required | `Insert` only | `L` |
| Mini-page | None | Any | One size class, `64..=M` |

| Kind | Dirty | Key exists |
| --- | --- | --- |
| `Insert` | Yes | Yes |
| `Delete` | Yes | No |
| `Cache` | No | Yes |
| `Phantom` | No | No |

- **Clean records repeat the base page.** A mini-page is discarded at every
  merge, so a `Cache` or `Phantom` record always agrees with the base page.
  A merge therefore applies only `MiniPage::dirty()` (`Insert` and `Delete`),
  and `MiniPage::is_clean()` identifies mini-pages that can be freed with zero
  disk I/O.
- **A base page never stores a tombstone.** A merge applies a `Delete` by
  removing the base key; a `Delete` for a key the base lacks is a no-op.
- **Reads go mini-page first.** `MiniPage::lookup_marking` answers `Found`
  (`Insert` or `Cache`), `Absent` (`Delete` or `Phantom`), or `Miss`; on `Miss`
  the base page decides, because a mini-page may hold only part of the leaf.
  `scan(base, mini, start, end)` always reads both and yields live
  `(KeyRef, &[u8])` pairs in key order.

## Writes and single-jump growth

Applying a record follows this precedence table:

| Incoming | Nothing buffered | Dirty buffered | Clean buffered |
| --- | --- | --- | --- |
| `Insert(v)` | Insert | Replace | Replace |
| `Delete` | Key-only tombstone | Replace | Replace |
| `Cache(v)`, `Phantom` | Insert | Skip (`SkippedDirty`) | Replace |

A `Delete` of an unbuffered key leaves a tombstone, because the base page may
hold the key. A clean record never replaces a dirty one, which is newer than
the base page.

`LeafFrames::buffer()` owns creation, compaction, cold-clean eviction, and growth:

```mermaid
flowchart TD
    B[LeafFrames::buffer] --> V["validate key non-empty & smallest_for(record)"]
    V --> E{leaf has Mini block?}
    E -->|no| A["alloc first_class, MiniPageMut::init, apply -> Buffered"]
    E -->|yes| T["mini.apply in place"]
    T -->|Applied / SkippedDirty| D[Buffered / SkippedDirty]
    T -->|NodeFull and holes| K["mini.compact, retry apply once -> Buffered"]
    K -->|still NodeFull| G
    T -->|NodeFull, no holes, or RecordTooLarge| G["clean over dirty key? -> SkippedDirty"]
    G -->|no| N{"next = classes.next(cap)?"}
    N -->|None: at M| NM[NeedsMerge: block unchanged]
    N -->|Some next| S["sum kept_other + record -> needed"]
    S -->|None: exceeds M| NM
    S -->|Some needed| J["alloc max(next, needed), copy_if (!= key) + apply, replace & free old"]
    J -->|alloc None| F[Ok None: buffer full, block unchanged]
    J -->|ok| D
```

- **Growth is where the cache forgets.** Copying into a larger class drops
  `Cache` and `Phantom` records whose reference bit is clear (upstream
  `copy_initialize_to`). Dirty records and referenced clean records are always
  kept, and the overwritten entry for `key` (if present) is excluded during
  `copy_if` so the grown page has zero dead holes.
- **At most one allocation per call.** `LeafFrames::buffer()` computes the exact
  post-eviction byte usage `kept_other + record` before allocating and jumps
  straight to `max(next, smallest_for(kept_other + record))`.
- **Nothing changes on failure.** Full circular buffer (`Ok(None)`),
  `WriteOutcome::NeedsMerge`, `WriteOutcome::SkippedDirty`, and invalid-record
  errors (`EmptyKey`, `RecordTooLarge`) all leave the leaf's block unchanged.
- **Second-chance relocation.** `LeafFrames::relocate_mini(leaf)` copies a
  mini-page into a fresh same-size block at the tail of the
  [circular buffer](bf-tree-circular-buffer.md), dropping unreferenced clean
  records and clearing reference bits. If the buffer has no room, the existing
  block stays intact.
- **Zero `unsafe`.** `bf-tree-mini-page` depends only on `bf-tree-leaf-node` and
  `thiserror`, with zero `unsafe` code.

## Size classes and the admission rule

The ladder is powers of two from 64 below the largest class `M`, then `M`:

```text
M = floor64(L - 5K - V - 24),  requiring M >= 64 and 32 + 8 + K + V <= M
```

At the defaults (`L = 4096`, `K = 64`, `V = 1024`) the ladder is 64, 128,
256, 512, 1024, 2048, 2688.

**Why this `M`.** Let `R = 8 + K + V` be the largest record and
`F = 16 + 2K` the largest finite fence pair. A base page holds at most
`L - 48` record bytes and a mini-page at most `M - 32`, so a merge has
`T <= (L - 48) + (M - 32)` bytes of records. Around the midpoint, the two
candidate split points differ by one record, so the better one has a larger
side of at most `T/2 + R/2`. That side fits when
`32 + F + T/2 + R/2 <= L`, which gives `M <= L - 5K - V - 24`. One two-way
split therefore always absorbs a merge, and a merge never returns
`CannotSplit`. The check `32 + R <= M` means a fresh mini-page at the
smallest fitting class takes any record, so a write after a merge always
succeeds.

## Reference bits

Each slot's clock reference bit lives directly in bit 15 of the 8-byte `Slot`
(`LeafNode([AtomicU8])`; see [shared pages](bf-tree-leaf-nodes.md#safety-and-verification)).
`LeafNode::get_marking` loads slot byte 5 with `Relaxed` ordering and runs
`fetch_or(0x80)` only if clear, so repeated hits avoid dirtying the cache line
and concurrent readers under the leaf's shared lock commute safely. Inserting
or compacting slots moves each bit automatically with its slot; copying into a
fresh mini-page (growth or `relocate`) starts with clear bits.

## In the tree

Each leaf's mapping-table entry holds its optional cached block (mini-page or
full page) under the leaf's reader-writer lock
([concurrency](bf-tree-concurrency.md)).

### Entry and residency

```rust
enum CachedBlock {
    None,
    Mini(Block),
    Full { block: Block, dirty: bool },
}

pub(super) struct LeafEntry {
    freed: bool,
    cached: CachedBlock,
    /// Changes (wrapping) on every block change. A read's hint applies
    /// only if it is unchanged.
    version: u32,
}

pub(super) enum Residency<'e> {
    Base,
    Mini(MiniPage<'e>),
    Full(&'e LeafNode),
}
```

- `CachedBlock` packs into `LeafEntry` with no extra heap allocation, keeping
  `RwLock<LeafEntry>` within 64 bytes and making invalid residency combinations
  unrepresentable.
- `residency()` views the block in place via `MiniPage::from_atomic` or
  `LeafNode::from_atomic(block.as_atomic_bytes())`.
- `LeafFrames::buffer` and `LeafFrames::relocate_mini` operate directly on
  `CachedBlock::Mini(block)`, bumping `version` on every write or block change.

### Writes, merges, and relocation

`put` and `remove` are blind: they buffer `Insert(value)` or `Delete`
without reading the base page.

```mermaid
flowchart TD
    A["route, X-lock leaf, validate route"] --> B["LeafFrames::buffer"]
    B -->|"Buffered or SkippedDirty"| Z[relocate if aging, done]
    B -->|"None: buffer full"| P["drop every guard, make_room, route again"]
    P --> A
    B -->|NeedsMerge| C["merge_leaf: take mini-page, load base into scratch"]
    C --> D["base.merge_batch_in_place(mini.dirty())"]
    D -->|Ok| E["write_through leaf"]
    D -->|NodeFull| F["split_leaf: fresh X-locked right leaf, base.merge_batch_split, write_through both, install"]
    E --> G["free mini-page block"]
    F --> G
    G --> H["place record into owning half under held locks"]
    H --> Z
```

- **Merge.** `Tree::merge_leaf` runs under X on the reachable leaf. If
  `mini.is_clean()`, the block is freed with no disk I/O. Otherwise it loads
  the base page, calls `base.merge_batch_in_place(mini.dirty())` (falling back
  to `base.merge_batch_split(right, mini.dirty())` on `NodeFull`), writes the
  result through, installs any split separator, and frees the mini-page block.
  On any error it puts the mini-page block back into the entry.
- **Placement under held locks.** After a merge, both halves remain X-locked;
  the pending record goes to the right half if `key >= separator`, otherwise to
  the original leaf. Because the incoming record is not folded into the merge,
  `M` stays `L - 5K - V - 24` (2688 at defaults) rather than `L - 6K - 2V - 32`
  (1600).
- **Relocation.** Under the leaf's X lock, `Tree::relocate` calls
  `self.leaves.relocate_mini(leaf)` when the block has aged into the
  second-chance region. If the circular buffer has no room, the old block stays
  intact; relocation never evicts.

### Reads, scans, and checkpoints

- `get_with` calls `mini.lookup_marking(key)` under S (`Found` and `Absent`
  answer without touching the store; `Miss` loads the base page).
- `scan_with` and `range` call `bf_tree_mini_page::scan(base, mini, start, end)`
  under S, receiving live `(KeyRef, &[u8])` pairs directly.
- `Tree::checkpoint` merges every mini-page and writes back every dirty full
  page before committing ([persistence](bf-tree-persistence.md#the-checkpoint-protocol)).
  Dropping a tree discards buffered records and returns all blocks to the
  circular buffer.
- `check_invariants` verifies each mini-page is a valid unfenced `LeafNode` with
  `classes.contains(mini.capacity())` and every key inside the leaf's fences.

## Verification

- **Page-overlay & admission tests (`bf-tree-mini-page/src/tests/mod.rs`):**
  Verifies `SizeClasses::derive` and the admission rule at full base + full
  `M`-class mini-page across 4 configurations, the full `MiniPageMut::apply`
  record-state precedence table, `MiniPage::lookup_marking`, `MiniPage::copy_if`
  reference-bit clearing, `scan` range merging, and `dirty()`-only merges.
- **Growth, relocation, & tree model (`bf-tree/src/tests/{overlay,model,second_chance}.rs`):**
  Verifies single-jump multi-class growth, `NeedsMerge` and `SkippedDirty`
  without allocation, second-chance relocation, and randomized tree workloads
  against a `BTreeMap` oracle across all caching policies and buffer sizes.

## Sources

- [BF-Tree paper](../references.md#bf-tree-paper): §3.1 (mini-pages), §3.2
  (shared layout), §5 (operations), §5.6 Table 1 (record states).
- Upstream at `f442e6172bf7e5483ff320d8e3ac16a70e31bbd6`:
  `src/mini_page_op.rs` (insert, merge), `src/storage.rs`
  (`copy_initialize_to`), `src/tree.rs` (`create_mem_page_size_classes`).
  peppydb derives `M` from the admission proof instead of a configured record
  size, never stores tombstones in base pages, jumps directly to the target
  size class on growth, and places the pending record after a merge under held
  locks instead of restarting the write.
