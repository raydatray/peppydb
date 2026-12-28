# BF-Tree leaf nodes

`bf-tree-leaf-node` implements `LeafNode`, the shared slotted-page byte format for
every leaf-level page in peppydb's [BF-Tree](architecture.md): on-disk base
leaf pages, cached full pages, and in-memory mini-pages. There is no
serialization layer — the bytes inside `LeafNode` are the exact on-disk and
in-slab representation.

## Memory layout

![LeafNode slotted layout, 32-byte Header, 8-byte Slot, and 8-byte Fence Slot](assets/leaf-node-layout.excalidraw.svg)

- **Capacities.** Multiples of 64 bytes, from 64 through 4096. All integers
  are little-endian and 1-byte aligned, so any buffer alignment works.
- **Disjoint regions.** A 32-byte `Header` starts the page, followed by the
  sorted 8-byte `Slot` directory (growing upward), the contiguous free gap
  (`remaining_size`), and variable-length key/value payloads (growing
  downward from the end of the page).
- **Fences & prefix compression.** Fenced pages reserve slots `0` (inclusive
  lower fence) and `1` (exclusive upper fence). Unbounded endpoints use
  sentinels `LOW_INFINITY = 0xFFFE` and `HIGH_INFINITY = 0xFFFF`. When both
  fences are finite, `prefix_len` is their longest common prefix: slot `0`
  stores the full lower fence, while slot `1` and every record omit the
  leading `prefix_len` bytes.
- **Roles.**

| Role | Fences | Record kinds | `ref_bit` | Capacity |
| --- | --- | --- | --- | --- |
| Base page (on disk) | Required | `Insert` only | Always `0` | `L` (`leaf_capacity`) |
| Full page (in RAM) | Required | `Insert` only | Always `0` | `L` |
| Mini-page (in RAM) | None | Any (`Insert`, `Delete`, `Cache`, `Phantom`) | Active (Slot bit 15) | Size class `64..=M` |

### Header (32 bytes)

| Bytes | Field | Meaning |
| --- | --- | --- |
| `0..2` | `count_and_flags: U16` | Total slot count (low 12 bits, including fences); bit 15 = `HAS_FENCES`; bits `12..14` reserved (`0`) |
| `2..4` | `capacity: U16` | Total page length in bytes |
| `4..6` | `remaining_size: U16` | Contiguous free bytes between the slot directory and payloads |
| `6..8` | `prefix_len: U16` | Shared prefix length of finite fences (`0` unless both fences are finite) |
| `8..16` | `reserved: U64` | Reserved bytes, validated `0` |
| `16..24` | `write_seq: U64` | Shadow-paging write sequence (`0` on pages never stored) |
| `24..28` | `leaf: U32` | Owning `LeafId` stamped on disk (`u32::MAX` = none) |
| `28..32` | `crc: U32` | CRC32C of the whole page with bytes `28..32` taken as zero |

### Slot (8 bytes)

| Bytes | Field | Meaning |
| --- | --- | --- |
| `0..2` | `offset: U16` | Page-relative start of stored key suffix (or `0xFFFE` / `0xFFFF` on unbounded fences) |
| `2..4` | `kind_and_key_len: U16` | High 2 bits = `RecordKind` (`00` Insert, `01` Delete, `10` Cache, `11` Phantom); low 14 bits = logical key length |
| `4..6` | `ref_and_value_len: U16` | Bit 15 (byte 5 bit 7) = `AtomicU8` clock `ref_bit` (mini-pages only; `0` on fenced pages); low 15 bits = value length (`0` on `Delete`/`Phantom`) |
| `6..8` | `preview: [u8; 2]` | First two bytes of stored key suffix, zero-padded |

Keys must be nonempty; values may be empty (`Insert(b"")` is distinct from
`Delete` / `Phantom`).

## Preview-first search

```mermaid
flowchart LR
    K["get / get_marking(key)"] --> S{"strip prefix?"}
    S -- "no" --> M["None (miss)"]
    S -- "yes: query" --> B["binary_search_by on\n8-byte atomic chunks"]
    B --> P{"slot.preview\n== query_word?"}
    P -- "strict < or >" --> B
    P -- "tie" --> C["compare payload suffix"]
    C -- "mismatch" --> B
    C -- "match" --> R["mark_ref (if get_marking)\nreturn RecordRef"]
```

- **Zero-copy keys.** Reads return `KeyRef<'p> { prefix, suffix }` without
  allocating. Because `preview` is zero-padded on the right, any strict
  big-endian `u16` inequality decides full lexicographic order without
  touching the payload region.
- **No fence decoding on reads.** Empty or out-of-range keys return `None`
  naturally; writes still enforce `EmptyKey` and `KeyOutOfRange`.

## Writes, compaction, and merges

```mermaid
flowchart TD
    U["upsert_if(key, state, should_replace)"] --> F{"key present?"}
    F -- "no" --> I["insert_at (needs 8 + suf + val <= free)"]
    F -- "yes" --> P{"should_replace?"}
    P -- "false" --> SK["Ok(Skipped)"]
    P -- "true" --> FIT{"val <= old value_len?"}
    FIT -- "yes" --> IP["overwrite in place\n(Delete/Phantom sets val_len=0)"]
    FIT -- "no" --> G["allocate new payload from free gap\n(old payload becomes hole)"]
    I -- "NodeFull" --> CP["compact() packs holes on 4 KiB stack"]
    G -- "NodeFull" --> CP
    CP -- "still full on base merge" --> SP["merge_batch_split -> Left + Right"]
```

| Operation | Input | Behavior |
| --- | --- | --- |
| `upsert` / `upsert_if` | `&[u8]` | Single binary search; overwrites in place when shrinking, allocates from gap when growing; errors leave bytes unchanged |
| `remove` | `&[u8]` | Shifts slot directory left, returns 8 B to gap, leaves payload as reclaimable hole |
| `compact` | `&mut self` | Early-returns `0` when no holes exist; packs reachable payloads on a 4 KiB stack buffer; preserves `ref_bit` |
| `merge_batch_in_place` | sorted dirty batch | Applies `Insert`/`Delete` to a fenced base page, emitting `Insert` only (`O(n)` via internal `push_record`); returns `NodeFull` unchanged on overflow |
| `merge_batch_split` | `right` + dirty batch | Picks split `(index, sep)` minimizing `(max used, \|left - right\|, index)` with recomputed prefixes; inherits `leaf`/`write_seq` and clears `crc = 0` |
| `seal` | `(LeafId, write_seq)` | Stamps `leaf`, `write_seq`, and CRC32C in one call before `LeafFrames::write_through` |

Public write methods (`init_with_fences`, `upsert`, `upsert_if`, `remove`)
accept plain `&[u8]`. Internal merge/split rebuilds (`init_fenced`,
`push_record`, `check_batch`) accept `KeyRef<'_>` directly to avoid per-key
heap allocations.

## Safety and verification

`bf-tree-leaf-node` is one of two crates on `tools/check-unsafe` (alongside
`bf-tree-circular-buffer`; see [build system](build-system.md#strict-by-default)),
with all `unsafe` confined to `lib/bf-tree-leaf-node/src/layout.rs`. Safety rests
on four invariants:

1. **Transparent DST layout.** `#[repr(transparent)] pub struct LeafNode([AtomicU8])`
   has identical fat-pointer layout and 1-byte alignment to `[AtomicU8]`.
2. **Interior mutability only on slot byte 5.** Under `&LeafNode`, concurrent
   readers only mutate bit 7 of slot byte 5 (`mark_ref`: relaxed load then
   `fetch_or(0x80)`).
3. **Disjoint immutable regions.** `&Header` (`[0..32)`) and `payload_slice`
   (`[directory_end..capacity)`) never overlap the slot directory and are
   never mutated while `&LeafNode` is shared.
4. **Exclusive plain-byte writes.** `&mut LeafNode` converts safely to
   `&mut [u8]` via `AtomicU8::get_mut_slice` (zero atomics on writes).

Untrusted bytes enter through three checked paths:

| Entry point | Cost | Used by |
| --- | --- | --- |
| `verify_stored_checksum` / `raw_header_stamps` | O(N) / O(1) | `Tree::open` before parsing raw disk pages |
| `LeafNode::validate` / `LeafNode::validate_bytes` | O(slots log slots) | `Tree::open`, debug `LeafFrames::load`, invariant checkers |
| `LeafNode::check_header` | O(1) | Release `LeafFrames::load` after open validated the store |

The crate is verified by a randomized differential model oracle (`tests/model.rs`),
corruption fuzzing (`tests/validate.rs`), and Miri (`@build/mode/miri`)
including multi-threaded `get_marking` alongside payload reads.

## Upstream differences

Follows [BF-Tree paper](../references.md#bf-tree-paper) §§3.2, 3.5 and
upstream `microsoft/bf-tree` (`src/nodes/leaf_node.rs`):

- Matches upstream's 32-byte header and 8-byte slot layout (including in-slot
  `ref_bit` at bit 15), replacing upstream's `next_level` with `reserved: U64`
  (zero) and replacing CPR `lsn`/`snapshot_version` with shadow-paging
  `write_seq`, 32-bit `leaf` stamp, and CRC32C.
- Allows empty values (`Insert(b"")` is distinct from absence) and clears
  `value_len = 0` on `Delete` so `compact()` reclaims deleted value bytes
  immediately.
