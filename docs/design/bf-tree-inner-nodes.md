# BF-Tree inner nodes

`bf-tree-inner-node` implements `InnerNode`, the packed routing-node format for
every level above the leaves in peppydb's [BF-Tree](architecture.md). Each node
views a caller-owned byte buffer in place via `zerocopy` (`0 unsafe`), storing
`n` strictly increasing, nonempty separator keys and `n + 1` fixed-width child
references (`ChildRef::Leaf(LeafId)` or `ChildRef::Inner(InnerId)`).

## Memory layout

![InnerNode memory layout](assets/inner-node-layout.excalidraw.svg)

- **Capacities.** Multiples of 64 bytes, from 64 through 4096 (normally 4096),
  bounded by `inner_capacity <= leaf_capacity` so every inner node fits inside
  one `PageStore` page. All integers are little-endian and 1-byte aligned, so
  any buffer alignment works.
- **Disjoint regions.** A 24-byte `Header` (holding `first_child`, `inner_id`,
  and `crc`) starts the node, followed by the sorted 8-byte `Slot` directory
  (growing right), the contiguous free gap (`remaining_size`), and
  variable-length payloads (growing left from the end of the buffer).
- **Densely packed.** Separators never change or delete after insertion, so no
  operation leaves a hole and no compaction exists.
- **Typed child IDs.** Every child in a node shares one `children_kind` (fixed
  by `first_child` at `init`). IDs are opaque `u64` values (`u64::MAX` reserved)
  resolved by the tree, never raw pointers or disk offsets.

### Header (24 bytes)

| Bytes | Field | Meaning |
| --- | --- | --- |
| `0..2` | `count: U16` | Number of separators `n` (excludes `first_child`) |
| `2..4` | `capacity: U16` | Total node length in bytes (`64..=4096`, step 64) |
| `4..6` | `remaining_size: U16` | Contiguous free bytes between the slot directory and payloads |
| `6..8` | `children_kind: U16` | `0` = `LeafId`, `1` = `InnerId` (shared by all `n + 1` children) |
| `8..16` | `first_child: U64` | Raw ID of child `0` (keys `< sep[0]`) |
| `16..20` | `inner_id: U32` | Owning `InnerId` stamped on disk by `seal` (`u32::MAX` = none) |
| `20..24` | `crc: U32` | CRC32C over the whole node with bytes `20..24` taken as zero (`0` in RAM) |

### Slot (8 bytes) and payload

| Bytes | Field | Meaning |
| --- | --- | --- |
| `0..2` | `offset: U16` | Node-relative start of the payload (`[key_tail][right_child]`) |
| `2..4` | `key_len: U16` | Full separator key length `k` (`k > 0`, including inline bytes) |
| `4..8` | `inline_key: [u8; 4]` | First `min(k, 4)` key bytes, zero-padded on the right |

The inline bytes are the stored prefix (not a duplicate preview). The payload at
`offset` stores only the remaining `max(k - 4, 0)` tail bytes followed by the
8-byte `right_child: U64`:

```text
entry_size(k) = 8 + max(k - 4, 0) + 8      // slot + key tail + right child
payload_start = 24 + 8 * count + remaining_size
```

## Routing and inline-prefix search

```mermaid
flowchart LR
    K["route(key)"] --> W["pack first <=4 bytes\ninto big-endian u32"]
    W --> B["partition_point over\nsorted Slot directory"]
    B --> P{"slot.inline_key\n== query_word?"}
    P -- "strict < or >" --> B
    P -- "tie" --> C["compare KeyRef\n(inline + tail)"]
    C --> B
    B --> R{"index == 0?"}
    R -- "yes" --> F["header.first_child"]
    R -- "no" --> RC["Slot[index - 1].right_child"]
```

- **Key partitioning.** `route(key)` returns the `ChildRef` whose key range
  contains `key`:
  - `key < sep[0]` -> `header.first_child`.
  - `sep[i] <= key < sep[i + 1]` -> `Slot[i].right_child`.
  - Equality routes right, matching lower-inclusive leaf fences. Every byte
    slice (including `&[]`) is a valid query.
- **Zero-copy reads.** `iter()` yields `SeparatorRef { key: KeyRef<'_>,
  right_child }` in key order without allocating (`prefix` borrows `inline_key`,
  `suffix` borrows the payload tail). Because `inline_key` is zero-padded on the
  right, any strict big-endian `u32` inequality decides full lexicographic order
  without touching payloads.

## Writes and splitting

```mermaid
flowchart TD
    I["try_insert(key, right)"] --> V["check: EmptyKey, ChildKindMismatch,\nSeparatorTooLarge, DuplicateSeparator"]
    V --> F{"entry_size <= free?"}
    F -- "yes" --> W["write [tail | right] in gap,\nshift slots right"]
    F -- "no: NodeFull" --> S["split_with_insert(right_storage, key, right)"]
    S --> P["choose_promotion over n + 1 entries:\nminimize (max_used, |left - right|, index)"]
    P --> B["build left in 4 KiB stack scratch,\nbuild right directly in right_storage"]
    B --> O["copy left into self;\nreturn promoted separator Vec&lt;u8&gt;"]
```

| Operation | Behavior |
| --- | --- |
| `init(bytes, first)` | Validates capacity, zeroes buffer, writes header with `first_child`, `inner_id = MAX`, `crc = 0`, and `0` separators |
| `validate(bytes)` | Validates untrusted bytes against all layout invariants with zero heap allocations |
| `seal(id)` / `verify_checksum(bytes)` | Stamps `inner_id` and CRC32C when persisting dirty nodes at checkpoint; verifies checksum on `Tree::open` (zero CRC work in RAM) |
| `try_insert(key, right)` | Inserts one separator + right child; errors leave all bytes unchanged |
| `split_with_insert(right_storage, key, right)` | Promotes separator `S[p]` to parent; `self` keeps `< S[p]` (with `first_child`), `right_storage` receives `> S[p]` (with `S[p].right_child` as its `first_child`); each side keeps `>= 1` separator |

- **Admission rule.** A separator fits in an empty node when
  `24 + entry_size(k) <= C`, but guaranteed splittability requires
  `entry_size(k) <= floor((C - 24) / 2)` so a full node always has `>= 2`
  separators before a pending entry triggers `split_with_insert`.
  `TreeConfig::validate` enforces this ([BF-Tree structure](bf-tree-structure.md#admission-rule)).

## Invariants, validation, and concurrency

Every node produced by `init`, `try_insert`, and `split_with_insert` satisfies:

1. Separators are nonempty and strictly increasing.
2. All `len() + 1` children share `header.children_kind` and avoid `u64::MAX`.
3. Each slot's `inline_key` holds the key's first `min(k, 4)` bytes followed by
   zero padding.
4. Payloads are disjoint and exactly partition `payload_start..capacity`.

`InnerNode::validate` checks all four invariants on untrusted bytes using a
fixed stack array (`[(u16, u16); 254]`, zero heap allocation) before callers
trust external bytes. Shared-reference readers (`&InnerNode`) are also total:
they clamp counts and offsets so `FromBytes` views over arbitrary bytes never
panic or read out of bounds.

Optimistic latch coupling (OLC) and version words live **outside** `InnerNode`
in `bf-tree`'s `InnerFrames` ([concurrency](bf-tree-concurrency.md#frames)): readers
descend lock-free over immutable 4 KiB `Arc<Image>` snapshots and validate the
parent frame's version after reading each child reference, while writers mutate
private copies on splits. `InnerFrames` also records which nodes changed since the last
commit, so checkpoints write only those to fresh pages, and `Tree::open`
reloads every node verbatim ([persistence](bf-tree-persistence.md#the-cut)).

## Upstream differences

Follows [BF-Tree paper](../references.md#bf-tree-paper) §§3.4–3.5 and upstream
`microsoft/bf-tree` (`src/nodes/inner_node.rs`):

- **24-byte structural header + explicit `first_child` + `inner_id`/`crc`**
  instead of upstream's 32-byte header (which embeds the OLC version and CPR
  snapshot metadata) plus a 16-byte dummy empty-key slot. Saves 24 bytes per
  node, adds self-verifying on-disk checksums, and keeps `InnerNode` unaligned
  and `0 unsafe`.
- **Typed opaque `ChildRef` IDs** instead of raw heap pointers / tagged page
  IDs, keeping node bytes position-independent and kind-checked.
- **Byte-balanced `split_with_insert`** over `n + 1` entries (including the
  pending separator) instead of count-midpoint splitting, plus rejecting
  duplicate separators as `DuplicateSeparator` rather than silently overwriting.
- **Borrowed zero-copy `KeyRef` iteration** instead of allocating a `Vec<u8>`
  per key.
