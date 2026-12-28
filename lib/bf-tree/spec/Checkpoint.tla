------------------------------ MODULE Checkpoint ------------------------------
\* Formal specification of bf-tree dirty inner-node persistence, checkpoint
\* cuts, FreePin snapshot reclamation, and crash recovery:
\*   - Writers acquire gate.read() around leaf write-throughs and across BOTH
\*     write_through + Inner::install on splits, preventing half-split cuts
\*   - Checkpoint acquires gate.write() (gate_readers = 0) to snapshot a
\*     consistent cut, releases gate, shadow-writes dirty inner/table pages
\*     concurrently with new writes, commits atomically, clears the dirty
\*     entry only if its version is unchanged, and frees replaced pages only
\*     when no FreePin snapshot is active
\*   - A pre-commit hook error aborts a checkpoint: its shadow pages are queued
\*     for a later commit, and the dirty entry stays
\*   - Crash at any step reloads RAM from committed and reclaims all orphaned
\*     unreferenced physical pages

EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxLeaves,      \* Maximum LeafIds (1..MaxLeaves)
    MaxPages,       \* Finite physical PageNumber pool (1..MaxPages)
    MaxOps,         \* Bound on total write/split steps for finite state space
    MaxCheckpoints  \* Bound on total checkpoint cuts for finite state space

VARIABLES
    \* In-memory tree state
    gate_readers,   \* Number of active gate.read() holders (0 or 1)
    split_step,     \* "idle" | "leaves_written" (mid-split under gate.read())
    live_leaves,    \* Subset of 1..MaxLeaves currently live in RAM
    leaf_page,      \* [1..MaxLeaves -> 0..MaxPages] (0 = absent)
    frame_ver,      \* Inner Frame.version (increments on each split)
    dirty_ver,      \* Frames.dirty entry of the inner node (0 = no entry)
    inner_children, \* Subset of 1..MaxLeaves routed to by inner node in RAM
    inner_page,     \* Committed inner node physical page in RAM (0 = none)
    ops_done,       \* Counter bounded by MaxOps
    cp_done,        \* Counter bounded by MaxCheckpoints

    \* Physical store state
    free_pages,     \* Set of currently free physical PageNumbers
    superseded,     \* Pages replaced by committed checkpoints, awaiting FreePin=0
    page_owner,     \* [1..MaxPages -> {"free", "leaf", "inner", "table"}]

    \* Committed superblock cut
    committed,      \* Record of durably committed (leaf_table, inner_page,
                    \*   inner_ver, inner_children, table_page)

    \* Active checkpoint state
    cp_phase,       \* "idle" | "cut_taken" | "flushed"
    cp_cut,         \* Snapshot taken under gate.write()
    cp_new_inner,   \* Shadow inner PageNumber allocated for this checkpoint (0 if clean)
    cp_new_table,   \* Shadow table PageNumber allocated for this checkpoint

    \* Active FreePin snapshot state
    pin_active,     \* BOOLEAN: whether a snapshot pins committed frees
    pinned_pages    \* Set of physical pages referenced by the pinned cut

vars == <<gate_readers, split_step, live_leaves, leaf_page, frame_ver,
          dirty_ver, inner_children, inner_page, ops_done, cp_done,
          free_pages, superseded, page_owner, committed, cp_phase, cp_cut,
          cp_new_inner, cp_new_table, pin_active, pinned_pages>>

\* --- Helpers ---

Pages == 1..MaxPages
Leaves == 1..MaxLeaves

MinPage(S) == CHOOSE p \in S : \A q \in S : p <= q

LeafPagesOf(tbl, ids) == { tbl[l] : l \in ids }

ReferencedBy(cut) ==
    LeafPagesOf(cut.leaf_table, cut.live_leaves)
    \union {cut.table_page}
    \union (IF cut.inner_page = 0 THEN {} ELSE {cut.inner_page})

EmptyCut ==
    [ live_leaves |-> {}, leaf_table |-> [l \in Leaves |-> 0],
      inner_page |-> 0, inner_ver |-> 0, inner_children |-> {},
      table_page |-> 0, dirty_inner |-> FALSE ]

\* --- Initial State ---
\* Tree::create allocates Leaf 1 -> Page 1, Inner -> Page 2, Table -> Page 3.

Init ==
    /\ gate_readers = 0
    /\ split_step = "idle"
    /\ live_leaves = {1}
    /\ leaf_page = [l \in Leaves |-> IF l = 1 THEN 1 ELSE 0]
    /\ frame_ver = 0
    /\ dirty_ver = 0
    /\ inner_children = {1}
    /\ inner_page = 2
    /\ ops_done = 0
    /\ cp_done = 0
    /\ free_pages = Pages \ {1, 2, 3}
    /\ superseded = {}
    /\ page_owner = [p \in Pages |->
                        IF p = 1 THEN "leaf"
                        ELSE IF p = 2 THEN "inner"
                        ELSE IF p = 3 THEN "table"
                        ELSE "free"]
    /\ committed = [ live_leaves |-> {1},
                     leaf_table |-> [l \in Leaves |-> IF l = 1 THEN 1 ELSE 0],
                     inner_page |-> 2,
                     inner_ver |-> 0,
                     inner_children |-> {1},
                     table_page |-> 3 ]
    /\ cp_phase = "idle"
    /\ cp_cut = EmptyCut
    /\ cp_new_inner = 0
    /\ cp_new_table = 0
    /\ pin_active = FALSE
    /\ pinned_pages = {}

\* --- Writer Actions ---

\* 1. Leaf write-through (no split): acquires and releases gate.read() around
\*    shadow-writing an existing leaf; inner frame version is untouched.
LeafWriteThrough(l) ==
    /\ split_step = "idle"
    /\ gate_readers = 0
    /\ ops_done < MaxOps
    /\ l \in live_leaves
    /\ free_pages # {}
    /\ LET p == MinPage(free_pages)
           old == leaf_page[l] IN
       /\ leaf_page' = [leaf_page EXCEPT ![l] = p]
       /\ free_pages' = free_pages \ {p}
       /\ page_owner' = [page_owner EXCEPT ![p] = "leaf"]
       /\ superseded' = superseded \union {old}
       /\ ops_done' = ops_done + 1
    /\ UNCHANGED <<gate_readers, split_step, live_leaves, frame_ver,
                   dirty_ver, inner_children, inner_page, cp_done,
                   committed, cp_phase, cp_cut, cp_new_inner, cp_new_table,
                   pin_active, pinned_pages>>

\* 2a. Begin leaf split: acquire gate.read(), shadow-write left + new right leaf.
SplitBegin(l) ==
    /\ split_step = "idle"
    /\ gate_readers = 0
    /\ ops_done < MaxOps
    /\ l \in live_leaves
    /\ Cardinality(live_leaves) < MaxLeaves
    /\ Cardinality(free_pages) >= 2
    /\ LET pLeft == MinPage(free_pages)
           pRight == MinPage(free_pages \ {pLeft})
           newLeaf == Cardinality(live_leaves) + 1
           oldLeft == leaf_page[l] IN
       /\ gate_readers' = 1
       /\ split_step' = "leaves_written"
       /\ live_leaves' = live_leaves \union {newLeaf}
       /\ leaf_page' = [leaf_page EXCEPT ![l] = pLeft, ![newLeaf] = pRight]
       /\ free_pages' = free_pages \ {pLeft, pRight}
       /\ page_owner' = [page_owner EXCEPT ![pLeft] = "leaf", ![pRight] = "leaf"]
       /\ superseded' = superseded \union {oldLeft}
       /\ ops_done' = ops_done + 1
    /\ UNCHANGED <<frame_ver, dirty_ver, inner_children, inner_page,
                   cp_done, committed, cp_phase, cp_cut, cp_new_inner,
                   cp_new_table, pin_active, pinned_pages>>

\* 2b. Finish leaf split: install new leaf into inner node (bumps Frame.version
\*     and records it in Frames.dirty) and release gate.read().
SplitInstall ==
    /\ split_step = "leaves_written"
    /\ gate_readers = 1
    /\ frame_ver' = frame_ver + 1
    /\ dirty_ver' = frame_ver + 1
    /\ inner_children' = live_leaves
    /\ gate_readers' = 0
    /\ split_step' = "idle"
    /\ UNCHANGED <<live_leaves, leaf_page, inner_page, ops_done,
                   cp_done, free_pages, superseded, page_owner, committed,
                   cp_phase, cp_cut, cp_new_inner, cp_new_table, pin_active,
                   pinned_pages>>

\* --- Checkpoint Actions ---

\* 3a. Take consistent cut under gate.write() (requires gate_readers = 0).
CheckpointCut ==
    /\ cp_phase = "idle"
    /\ gate_readers = 0
    /\ cp_done < MaxCheckpoints
    /\ cp_cut' = [ live_leaves |-> live_leaves,
                   leaf_table |-> leaf_page,
                   inner_page |-> inner_page,
                   inner_ver |-> frame_ver,
                   inner_children |-> inner_children,
                   table_page |-> committed.table_page,
                   dirty_inner |-> (dirty_ver # 0) ]
    /\ cp_phase' = "cut_taken"
    /\ cp_done' = cp_done + 1
    /\ UNCHANGED <<gate_readers, split_step, live_leaves, leaf_page, frame_ver,
                   dirty_ver, inner_children, inner_page, ops_done,
                   free_pages, superseded, page_owner, committed,
                   cp_new_inner, cp_new_table, pin_active, pinned_pages>>

\* 3b. Shadow-write dirty inner node (if dirty) and new table page outside gate.
CheckpointFlushClean ==
    /\ cp_phase = "cut_taken"
    /\ ~cp_cut.dirty_inner
    /\ free_pages # {}
    /\ LET pTable == MinPage(free_pages) IN
       /\ cp_new_inner' = 0
       /\ cp_new_table' = pTable
       /\ free_pages' = free_pages \ {pTable}
       /\ page_owner' = [page_owner EXCEPT ![pTable] = "table"]
       /\ cp_phase' = "flushed"
    /\ UNCHANGED <<gate_readers, split_step, live_leaves, leaf_page, frame_ver,
                   dirty_ver, inner_children, inner_page, ops_done, cp_done,
                   superseded, committed, cp_cut, pin_active, pinned_pages>>

CheckpointFlushDirty ==
    /\ cp_phase = "cut_taken"
    /\ cp_cut.dirty_inner
    /\ Cardinality(free_pages) >= 2
    /\ LET pInner == MinPage(free_pages)
           pTable == MinPage(free_pages \ {pInner}) IN
       /\ cp_new_inner' = pInner
       /\ cp_new_table' = pTable
       /\ free_pages' = free_pages \ {pInner, pTable}
       /\ page_owner' = [page_owner EXCEPT ![pInner] = "inner", ![pTable] = "table"]
       /\ cp_phase' = "flushed"
    /\ UNCHANGED <<gate_readers, split_step, live_leaves, leaf_page, frame_ver,
                   dirty_ver, inner_children, inner_page, ops_done, cp_done,
                   superseded, committed, cp_cut, pin_active, pinned_pages>>

\* 3c. Commit superblock atomically, clear the dirty entry unless a split has
\*     advanced it since the cut, and queue old pages.
CheckpointCommit ==
    /\ cp_phase = "flushed"
    /\ LET nextInner == IF cp_cut.dirty_inner THEN cp_new_inner ELSE cp_cut.inner_page
           replacedInner == IF cp_cut.dirty_inner THEN {committed.inner_page} ELSE {}
           replacedTable == {committed.table_page}
           oldCommitRefs == ReferencedBy(committed)
           newCommit == [ live_leaves |-> cp_cut.live_leaves,
                          leaf_table |-> cp_cut.leaf_table,
                          inner_page |-> nextInner,
                          inner_ver |-> cp_cut.inner_ver,
                          inner_children |-> cp_cut.inner_children,
                          table_page |-> cp_new_table ]
           newCommitRefs == ReferencedBy(newCommit) IN
       /\ committed' = newCommit
       /\ inner_page' = nextInner
       /\ dirty_ver' = IF dirty_ver = cp_cut.inner_ver THEN 0 ELSE dirty_ver
       /\ superseded' = (superseded \union replacedInner \union replacedTable
                         \union (oldCommitRefs \ newCommitRefs)) \ newCommitRefs
       /\ cp_phase' = "idle"
       /\ cp_cut' = EmptyCut
       /\ cp_new_inner' = 0
       /\ cp_new_table' = 0
    /\ UNCHANGED <<gate_readers, split_step, live_leaves, leaf_page, frame_ver,
                   inner_children, ops_done, cp_done, free_pages, page_owner,
                   pin_active, pinned_pages>>

\* 3d. A pre-commit hook error aborts the checkpoint: nothing is committed, the
\*     dirty entry stays, and the shadow pages wait for a later commit.
CheckpointAbort ==
    /\ cp_phase = "flushed"
    /\ superseded' = superseded \union ({cp_new_inner, cp_new_table} \ {0})
    /\ cp_phase' = "idle"
    /\ cp_cut' = EmptyCut
    /\ cp_new_inner' = 0
    /\ cp_new_table' = 0
    /\ UNCHANGED <<gate_readers, split_step, live_leaves, leaf_page, frame_ver,
                   dirty_ver, inner_children, inner_page, ops_done, cp_done,
                   free_pages, page_owner, committed, pin_active, pinned_pages>>

\* --- FreePin Snapshot & Page Reclamation ---

\* 4a. Begin snapshot: pin all pages referenced by the current committed cut.
PinBegin ==
    /\ ~pin_active
    /\ pin_active' = TRUE
    /\ pinned_pages' = ReferencedBy(committed)
    /\ UNCHANGED <<gate_readers, split_step, live_leaves, leaf_page, frame_ver,
                   dirty_ver, inner_children, inner_page, ops_done, cp_done,
                   free_pages, superseded, page_owner, committed, cp_phase,
                   cp_cut, cp_new_inner, cp_new_table>>

\* 4b. End snapshot: release FreePin.
PinEnd ==
    /\ pin_active
    /\ pin_active' = FALSE
    /\ pinned_pages' = {}
    /\ UNCHANGED <<gate_readers, split_step, live_leaves, leaf_page, frame_ver,
                   dirty_ver, inner_children, inner_page, ops_done, cp_done,
                   free_pages, superseded, page_owner, committed, cp_phase,
                   cp_cut, cp_new_inner, cp_new_table>>

\* 5. Reclaim superseded pages not referenced by committed, live RAM, or an
\*    in-flight checkpoint cut, provided no FreePin snapshot is active.
Reclaim ==
    /\ ~pin_active
    /\ LET liveRefs == LeafPagesOf(leaf_page, live_leaves)
                       \union {inner_page}
           cpRefs == IF cp_phase = "idle" THEN {}
                     ELSE ReferencedBy(cp_cut) \union ({cp_new_inner, cp_new_table} \ {0})
           protected == ReferencedBy(committed) \union liveRefs \union cpRefs
           reclaimable == superseded \ protected IN
       /\ reclaimable # {}
       /\ free_pages' = free_pages \union reclaimable
       /\ superseded' = superseded \ reclaimable
       /\ page_owner' = [p \in Pages |-> IF p \in reclaimable THEN "free" ELSE page_owner[p]]
    /\ UNCHANGED <<gate_readers, split_step, live_leaves, leaf_page, frame_ver,
                   dirty_ver, inner_children, inner_page, ops_done, cp_done,
                   committed, cp_phase, cp_cut, cp_new_inner, cp_new_table,
                   pin_active, pinned_pages>>

\* --- Crash and Reopen ---

\* 6. Crash at any step and reopen from committed: restore RAM from committed,
\*    clear the dirty entry, and free every unreferenced page.
CrashReopen ==
    /\ LET kept == ReferencedBy(committed) IN
       /\ gate_readers' = 0
       /\ split_step' = "idle"
       /\ live_leaves' = committed.live_leaves
       /\ leaf_page' = committed.leaf_table
       /\ frame_ver' = committed.inner_ver
       /\ dirty_ver' = 0
       /\ inner_children' = committed.inner_children
       /\ inner_page' = committed.inner_page
       /\ free_pages' = Pages \ kept
       /\ superseded' = {}
       /\ page_owner' = [p \in Pages |-> IF p \in kept THEN page_owner[p] ELSE "free"]
       /\ cp_phase' = "idle"
       /\ cp_cut' = EmptyCut
       /\ cp_new_inner' = 0
       /\ cp_new_table' = 0
       /\ pin_active' = FALSE
       /\ pinned_pages' = {}
    /\ UNCHANGED <<ops_done, cp_done, committed>>

Next ==
    \/ \E l \in Leaves : LeafWriteThrough(l)
    \/ \E l \in Leaves : SplitBegin(l)
    \/ SplitInstall
    \/ CheckpointCut
    \/ CheckpointFlushClean
    \/ CheckpointFlushDirty
    \/ CheckpointCommit
    \/ CheckpointAbort
    \/ PinBegin
    \/ PinEnd
    \/ Reclaim
    \/ CrashReopen

Spec == Init /\ [][Next]_vars

\* --- Safety Invariants ---

\* 1. Committed cut never contains a half-split: inner routing children and
\*    committed LeafTable live leaves always agree exactly.
CommittedCutConsistent ==
    committed.inner_children = committed.live_leaves

\* 2. Every physical page referenced by the committed superblock is allocated
\*    (not free) and carries the expected page kind.
CommittedPagesValid ==
    /\ \A p \in ReferencedBy(committed) : p \notin free_pages
    /\ \A l \in committed.live_leaves : page_owner[committed.leaf_table[l]] = "leaf"
    /\ page_owner[committed.inner_page] = "inner"
    /\ page_owner[committed.table_page] = "table"

\* 3. While FreePin is held, no page in the pinned committed cut is ever freed.
PinnedPagesPreserved ==
    pin_active => \A p \in pinned_pages : p \notin free_pages

\* 4. No split is lost, even one between a cut and its commit or one whose
\*    checkpoint aborts: the inner node has a dirty entry, at its current
\*    version, exactly while RAM is newer than the committed node.
DirtyNotLost ==
    dirty_ver = IF frame_ver # committed.inner_ver THEN frame_ver ELSE 0

\* 5. No allocated page is simultaneously in free_pages.
FreePagesMarkedFree ==
    \A p \in Pages : (p \in free_pages) <=> (page_owner[p] = "free")
=============================================================================
