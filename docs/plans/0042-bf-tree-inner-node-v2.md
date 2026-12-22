# 0042: Rename and simplify `bf-tree-inner-node`

**Status:** Completed

**Design references:** [BF-Tree inner nodes](../design/bf-tree-inner-nodes.md)
**Follow-up plan:** [0043: Persisted dirty inner nodes and shadow-paged ID tables](./0043-bf-tree-inner-persistence.md)

## Goal and scope

Audit and simplify the `bf-tree-inner` crate (currently 636 non-test LOC across
5 files, `0 unsafe`) to match the minimalism and documentation bar established
for `bf-tree-circular-buffer`, `bf-tree-page`, `bf-tree-mini-page`, and
`bf-tree-store`:

- Rename the crate from `bf-tree-inner` to `bf-tree-inner-node` so its name
  explicitly names the node layout (`InnerNode`), matching `bf-tree-page` and
  `bf-tree-mini-page` (leaving room for a separate OLC routing crate later).
- Remove unused public API with zero callers in `bf-tree`: `replace_child`,
  `InnerError::InvalidChildIndex`, and `free_bytes`.
- Eliminate the redundant 4 KiB stack buffer (`right_image`) and `memcpy` in
  `InnerNode::split_with_insert` by initializing caller-owned `right_storage`
  directly after `choose_promotion` succeeds.
- Add `InnerNode::validate` (structural invariant check on `&[u8]`) so future
  persistence ([Plan 0043](./0043-bf-tree-inner-persistence.md)) can validate
  `InnerNode` bytes loaded from disk without duplicating layout knowledge.
- Consolidate the 5 small source files (`lib`, `layout`, `read`, `write`,
  `split`) into `src/lib.rs` + `src/layout.rs` (matching `bf-tree-page`) and
  tests into `src/tests/{mod,model}.rs`.
- Add `docs/design/assets/inner-node-layout.excalidraw.svg` and refresh
  `docs/design/bf-tree-inner-nodes.md`.

- **In scope:**
  - Rename `lib/bf-tree-inner` → `lib/bf-tree-inner-node` (`BUCK`,
    `tools/autocargo`, `bf-tree` imports/deps).
  - API cleanup (`replace_child`, `InvalidChildIndex`, `free_bytes` removed;
    `InnerNode::validate` added).
  - Direct `right_storage` initialization in `split_with_insert`.
  - Source and test consolidation (`src/{lib,layout}.rs`, `src/tests/{mod,model}.rs`).
  - Design doc refresh + `.excalidraw.svg` memory layout diagram.
- **Out of scope:**
  - Extracting OLC (`frames.rs` + `inner.rs`) out of `bf-tree` into a separate
    crate (deferred to the `bf-tree` audit).
  - Persisting `InnerNode`s and ID tables on disk (covered in
    [Plan 0043](./0043-bf-tree-inner-persistence.md)).
  - Lifting the 4096 B node capacity ceiling.
- **Done when:**
  - `tools/fmt.sh`, `tools/clippy.sh`, `tools/autocargo --check`, and all
    affected Buck2 test targets pass.
  - `bf-tree-inner-node` remains `0 unsafe` with minimal, well-ordered API.
  - `docs/design/bf-tree-inner-nodes.md` reflects the renamed crate and embeds
    `docs/design/assets/inner-node-layout.excalidraw.svg`.

## Approach

### Simplified public API (`src/lib.rs`, `0 unsafe`)

```rust
pub const HEADER_BYTES: usize = 16;
pub fn entry_size(key_len: usize) -> usize;

pub enum InnerError {
    InvalidCapacity,
    CapacityMismatch,
    EmptyKey,
    ChildKindMismatch,
    SeparatorTooLarge,
    DuplicateSeparator,
    NodeFull,
    CannotSplit,
    CorruptNode,
}

impl InnerNode {
    // Constructors & validation
    pub fn init(bytes: &mut [u8], first: ChildRef) -> Result<&mut Self, InnerError>;
    pub fn validate(bytes: &[u8]) -> Result<&Self, InnerError>;
    pub fn check_capacity(capacity: usize) -> Result<(), InnerError>;

    // Readers
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn child_count(&self) -> usize;
    pub fn capacity(&self) -> usize;
    pub fn first_child(&self) -> ChildRef;
    pub fn child_at(&self, index: usize) -> Option<ChildRef>;
    pub fn route(&self, key: &[u8]) -> ChildRef;
    pub fn iter(&self) -> Iter<'_>;

    // Writers
    pub fn try_insert(&mut self, key: &[u8], right: ChildRef) -> Result<(), InnerError>;
    pub fn split_with_insert(
        &mut self,
        right_storage: &mut [u8],
        key: &[u8],
        right_child: ChildRef,
    ) -> Result<Vec<u8>, InnerError>;
}
```

### Direct `right_storage` write in `split_with_insert`

Previously `split_with_insert` allocated two 4 KiB stack arrays (`left_image`
and `right_image`), built both halves into them, and copied `right_image` into
`right_storage`. Because `choose_promotion` runs before any mutation and
validates that both halves fit, `right_storage` can be initialized directly
once `choose_promotion` succeeds, removing one 4 KiB stack array and one
full-node `memcpy`.

### `InnerNode::validate` for on-disk loading

`InnerNode::validate(bytes: &[u8]) -> Result<&Self, InnerError>` verifies:
- `bytes.len()` passes `check_capacity` and equals `header.capacity`.
- `first_child` decodes as a valid `ChildRef`.
- `separator_count` slots fit before `payload_start <= capacity`.
- Every slot's `right_child` decodes as the same `ChildRef` kind as
  `first_child`, its `(offset, key_len)` lies inside `payload_start..capacity`
  with `key_len > 0`, and separator keys are strictly increasing.

## Decisions and trade-offs

- **Sequence Plan 0042 before Plan 0043:** Renaming and cleaning up
  `bf-tree-inner-node` first gives Plan 0043 the final crate name, clean API,
  and `InnerNode::validate` without rename churn or restacking.
- **Keep OLC separate from `bf-tree-inner-node`:** Keeps the node-layout crate
  `0 unsafe` with zero concurrency dependencies (`bf-tree-node-id`, `thiserror`,
  `zerocopy` only), matching `bf-tree-page` and `bf-tree-mini-page`.

## Proposed commit stack

### `[1/4][bf-tree-inner-node-v2][plan] draft inner-node rename and cleanup plan`

- **Purpose:** Record Plan 0042 (`docs/plans/0042-bf-tree-inner-node-v2.md`).
- **Core changes:** Add `docs/plans/0042-bf-tree-inner-node-v2.md`.
- **Verification:** Plan review.

### `[2/4][bf-tree-inner-node-v2][rename] rename bf-tree-inner to bf-tree-inner-node`

- **Purpose:** Move `lib/bf-tree-inner` → `lib/bf-tree-inner-node` and update
  `BUCK`, generated `Cargo.toml` (`tools/autocargo`), and `bf-tree` imports.
- **Core changes:** Mechanical directory rename + `BUCK` / import updates.
- **Verification:** `tools/autocargo --check`, `tools/clippy.sh`,
  `tools/buck2 test //lib/bf-tree-inner-node/... //lib/bf-tree/...`.

### `[3/4][bf-tree-inner-node-v2][cleanup] simplify API, add validate, avoid split copy, and consolidate`

- **Purpose:** Remove `replace_child`, `InvalidChildIndex`, and `free_bytes`;
  add `InnerNode::validate` (with corruption tests); write directly to
  `right_storage` in `split_with_insert`; consolidate into `src/lib.rs` and
  `src/tests/{mod,model}.rs`.
- **Core changes:** Refactor `lib/bf-tree-inner-node/src/`.
- **Verification:** `tools/fmt.sh`, `tools/clippy.sh`,
  `tools/buck2 test //lib/bf-tree-inner-node/... //lib/bf-tree/...`.

### `[4/4][bf-tree-inner-node-v2][docs] add layout diagram, refresh docs, and finalize plan`

- **Purpose:** Add `docs/design/assets/inner-node-layout.excalidraw.svg`,
  update `docs/design/bf-tree-inner-nodes.md`, and finalize Plan 0042.
- **Core changes:** SVG diagram + design doc + Plan 0042 status/outcomes.
- **Verification:** Scoped `buck2 uquery` test run.

## Open questions

1. Does `InnerNode::validate` belong in Plan 0042 (now, keeping 0043 purely in
   `bf-tree-store` + `bf-tree`) or wait until Plan 0043?

## Verification strategy

| Check | Command or procedure | Expected result |
| --- | --- | --- |
| Formatting | `tools/fmt.sh` | Clean |
| Clippy & unsafe allowlist | `tools/clippy.sh` | All targets clean; `bf-tree-inner-node` stays `0 unsafe` |
| Generated Cargo manifests | `tools/autocargo --check` | Clean |
| Affected Buck2 targets | `tools/buck2 uquery 'kind("rust_library\|rust_test\|go_test\|peppy_tla_test", rdeps(//bin/... + //lib/... + //proto/..., owner("lib/bf-tree-inner-node/src/lib.rs")))' \| xargs tools/buck2 test` | All affected targets pass |

## Progress

- [x] Agree on the design and commit stack with the user.
- [x] `[1/4][bf-tree-inner-node-v2][plan] draft inner-node rename and cleanup plan`
- [x] `[2/4][bf-tree-inner-node-v2][rename] rename bf-tree-inner to bf-tree-inner-node`
- [x] `[3/4][bf-tree-inner-node-v2][cleanup] simplify API, add validate, avoid split copy, and consolidate`
- [x] `[4/4][bf-tree-inner-node-v2][docs] add layout diagram, refresh docs, and finalize plan`
- [x] Complete verification and update design docs.

## Discoveries and plan changes

- **`InnerNode::validate` zero-allocation partition check:** `validate` checks
  exact non-overlapping payload partitioning (`payload_start..capacity`) using
  a fixed stack array `[(u16, u16); 255]` (`MAX_SLOTS = (4096 - 16) / 16`),
  enforcing both non-overlap and exact `remaining_size` consistency without
  heap allocation. It also checks zero padding in `Slot.inline_key` so
  `inline_word` integer comparisons always match `KeyRef::cmp_bytes`.
- **Verification outcomes:**
  - `tools/fmt.sh`: clean.
  - `tools/clippy.sh`: 48 targets clean (`bf-tree-inner-node` stays `0 unsafe`).
  - `tools/autocargo --check`: 23 files up to date.
  - Affected `buck2 uquery` `rdeps` suite (15 targets across
    `bf-tree-inner-node`, `bf-tree`, `engine`, `server-raft`, `server`,
    `lincheck`): 14 passed on the parallel run; `//lib/lincheck:lincheck-test`
    hit a transient leader-transfer timing flake under full-suite CPU load and
    passed on immediate re-run (`10.4s`).
