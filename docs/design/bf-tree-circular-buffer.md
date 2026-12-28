# Circular buffer

`bf-tree-circular-buffer` bounds the memory occupied by mini-pages and cached
full pages (BF-Tree paper §4). It is page-agnostic: it hands out fixed-size
byte blocks from a single slab, with zero heap allocations after creation.

## Memory layout

![CircularBuffer memory layout and 8-byte BlockHeader format](assets/circular-buffer-layout.excalidraw.svg)

- **Strictly bounded RAM.** All per-block metadata lives inside the slab's
  `capacity` bytes. Logical addresses increase monotonically across laps; a
  block's slab offset is `addr & (capacity - 1)`.
- **8-byte intrusive header (`BlockHeader`).** Packs `owner: u32`,
  `span_units: u16` (in 8-byte units), `state: BlockState`, and `flags: u8`
  (`Kind`, `freed_while_claimed`, 6-bit class index). `Block` exposes only
  payload bytes `[8..8 + size]`, so safe callers cannot touch headers.
- **O(1) intrusive free lists.** `State` stores `free_head: Box<[u64]>` (one
  head per class). `Freed` blocks store `[prev: u64, next: u64]` in their first
  16 dead payload bytes (classes must be multiples of 8, `>= 16` B, at most 64
  classes). Push, pop, and head-pass unlinking are all O(1) with zero stale
  entries.
- **Wrap fillers.** A block never crosses the end of the slab; a dead `Filler`
  (always a multiple of 8 bytes, so it fits an 8-byte header) pads the end
  first. Requiring `capacity >= 2 * (largest_class + 8)` guarantees an empty
  buffer fits the largest block from any `tail` offset.
- **Budget.** `used = tail - head <= capacity`. Dead blocks behind `head` keep
  their space until `head` passes them.

## Block states

```mermaid
stateDiagram-v2
    [*] --> Live: alloc (bump or hole reuse)
    [*] --> Filler: alloc wraps end of slab
    Live --> Freed: free outside region & behind head
    Live --> Tombstone: free in region or at head
    Freed --> Live: alloc reuses same-class hole (LIFO)
    Freed --> Tombstone: alloc pops hole aged into region
    Live --> Evicting: claim_victim (oldest Live)
    Evicting --> Live: unclaim (not freed)
    Evicting --> Evicting: free (handle consumed, claim kept)
    Evicting --> Evicted: retire, or unclaim after free
    Freed --> [*]: head passes (O(1) unlink)
    Tombstone --> [*]: head passes
    Evicted --> [*]: head passes
    Filler --> [*]: head passes
```

- **Exact-class holes (LIFO).** Allocations reuse the newest hole of the exact
  requested class; larger-class holes are never split or reused for smaller
  requests. Reused holes keep their original address, so they age toward `head`
  sooner than tail allocations.
- **Second-chance region.** The oldest `second_chance_percent` of `capacity`
  measured back from `tail`. Blocks freed there (or holes that age into it)
  become tombstones; accessing a live block there copies it to `tail`.
- **FIFO claims.** `claim_victim` marks the oldest `Live` block `Evicting`.
  Claimed blocks are never reused and hold `head` until `retire` or `unclaim`.
  Multiple evictors hold distinct claims; a `Victim` grants no byte access.

## Safety and verification

`bf-tree-circular-buffer` is one of two crates on `tools/check-unsafe`
(alongside `bf-tree-leaf-node`; see [build system](build-system.md#strict-by-default)),
with `unsafe` confined to `slab.rs`, `block.rs`, and `state.rs`. Safety rests
on five invariants:

1. **Disjoint live handles.** Ranges come only from `tail` or an unlinked
   `Freed` hole, never overlap, and `retire` panics unless `free` already
   consumed the `Block`.
2. **Headers and links never alias live payloads.** `Block` covers only
   `[offset + 8, offset + 8 + len)`. Links in `[offset + 8, offset + 24)` are
   read/written only while `state == Freed` under `Mutex<State>`.
3. **Slab ownership.** `free` verifies the `Block` pointer lies inside this
   slab at its address's expected offset and matches a live/claimed header.
4. **Slab outlives handles.** `Drop` leaks the slab if `outstanding > 0`.
5. **Borrow exclusivity.** `AsRef<[u8]>` / `AsMut<[u8]>` enforce Rust aliasing
   per `Block`.

The state machine is exhaustively model-checked in
`lib/bf-tree-circular-buffer/spec/CircularBuffer.tla`, and the Rust crate
(differential oracle + threaded stress) runs under Miri (`@build/mode/miri`).

## Locking

- **Innermost mutex.** `bf_tree_sync::Mutex<State>` sits at the bottom of the
  [lock order](bf-tree-concurrency.md#lock-order): callers may hold a leaf lock,
  and the buffer calls nothing while holding it. Payload reads, writes, and
  zeroing happen outside the mutex; handoff through `free` -> `alloc`
  establishes happens-before ordering.
- **Lock-free aging check.** `in_second_chance` reads a relaxed atomic copy of
  `tail` without locking; slight staleness only shifts which block relocates.

## Use in the tree

Each tree owns one `CircularBuffer` inside `LeafFrames`
([leaf storage](bf-tree-leaf-store.md)). Its size classes are the
[mini-page ladder](bf-tree-mini-page.md#size-classes-and-the-admission-rule)
plus the leaf page size `L` (`TreeConfig::leaf_capacity`) for cached full pages.
Every leaf entry holds at most one block (`Mini` or `Full`), accessed only under
that leaf's lock.

### Full-block events (under owner X lock)

| Event | Function | Effect |
| --- | --- | --- |
| Read/scan promotion | `Tree::promote` | Allocates clean `Full` block (no eviction). |
| Write-driven merge | `Tree::keep_merged` | Allocates clean `Full` block for merged page (no eviction). |
| Direct write | `Tree::place` | Mutates in place, sets `dirty`. |
| Overflow | `LeafFrames::release_full` | Writes back if dirty, frees block -> `Base`. |
| Eviction | `Tree::evict` | Writes back if dirty (else no I/O), frees block, retires claim. |
| Relocation | `Tree::relocate` | Copies to fresh `Full` block at `tail`, preserves `dirty`. |
| Checkpoint | `LeafFrames::write_back` | Writes back dirty page, clears `dirty`; block stays. |

### Eviction and second chance

```mermaid
sequenceDiagram
    participant W as Writer
    participant CB as CircularBuffer
    participant L as Owner leaf
    participant S as Page store
    W->>W: alloc returns None, drop leaf guards
    loop until has_room(need + capacity / 16)
        W->>CB: claim_victim()
        CB-->>W: Victim(addr, owner, kind)
        W->>L: lock X by owner ID
        alt entry still holds addr
            W->>S: write back full page / merge mini-page
            W->>CB: free(block) (claim kept)
        end
        W->>L: unlock
        W->>CB: retire(victim)
    end
    W->>W: re-route and retry write
```

- **No eviction under a leaf lock.** Writers drop all leaf guards before
  calling `Tree::make_room`, avoiding self-deadlock and ABBA cycles.
- **Batch slack (`capacity / 16`).** `make_room` evicts past `need` by
  `capacity / 16` so the buffer does not hover full and starve best-effort
  relocation.
- **Stalled-head trade-off.** A slow evictor at `head` blocks space reclamation
  until it retires; other writers may evict live blocks behind it until seeing
  `Claim::Busy` and yielding. Progress is preserved because no waiter holds a
  leaf lock.
- **Second-chance relocation (`Tree::relocate`).** On access inside the
  second-chance region, writes relocate under their X lock; readers/scans note
  `(leaf_id, version)` under S, then attempt a non-blocking `try_write` after
  dropping S. Relocation never evicts; for mini-pages it drops cold clean
  records (`Mini::copy_into(fresh, true)`).
- **Deferred hints.** When read/scan caching lacks room, `Tree::finish_deferred`
  evicts only clean full pages and cache-only mini-pages, stopping and
  unclaiming at the first dirty mini-page ([caching](bf-tree-caching.md#deferral)).

### Configuration

| Setting | Default | Rule |
| --- | --- | --- |
| `circular_buffer_bytes` | `32 MiB` | Power of two, `>= 2 * (L + 8)` (`L = leaf_capacity`); validated without allocating |
| `second_chance_percent` | `10` | `0..=100` (`0` disables relocation and region tombstoning) |

Both are runtime settings (not recorded in the superblock).

### Guarantees

- `used() <= capacity` holds after every operation.
- No circular-buffer-full error surfaces to tree callers; writers evict and
  retry (only store I/O errors propagate).
- Eviction is strictly FIFO except for access-time relocation.
- Every claim terminates in `retire` or `unclaim`, including on lock/I/O errors.
- Dirty blocks are freed only after their merged or full pages are written through.

## Upstream differences

Follows [BF-Tree paper](../references.md#bf-tree-paper) §4 and upstream
`microsoft/bf-tree` (`src/circular_buffer/mod.rs`, `freelist.rs`):

- Matches upstream's 8-byte in-slab header footprint, but packs `owner` in the
  header so the buffer stays decoupled from page layouts.
- Uses doubly-linked dead-payload free lists (O(1) head unlinking vs. upstream's
  O(n) singly-linked scan).
- Claims the oldest live block instead of advancing an eviction cursor range,
  lets `free` advance a dead head, and guards all free lists with one mutex.
