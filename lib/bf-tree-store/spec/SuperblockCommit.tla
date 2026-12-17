-------------------------- MODULE SuperblockCommit --------------------------
\* Formal specification of bf-tree-store dual-superblock ping-pong commits:
\*   - Two 4096-byte superblock copies (slots 0 and 1); create initializes both
\*     to checkpoint_id = 0 and syncs
\*   - Commit syncs page writes, writes copy[(committed + 1) % 2], syncs the
\*     file, and only then advances in-memory committed state
\*   - Crash can occur at any step; unsynced superblock copy may drop, tear, or
\*     land intact; unsynced pages may drop or land
\*   - Reopen runs Superblock::select, picking the higher intact checkpoint_id

EXTENDS Naturals

CONSTANTS
    MaxCheckpoint,  \* Finite upper bound on checkpoint_id
    Pages           \* Set of logical page IDs tracked across syncs

VARIABLES
    copy,           \* [0..1 -> [status: {"intact", "torn"}, id: 0..MaxCheckpoint]]
    pending_copy,   \* "none" or [slot: 0..1, id: 1..MaxCheckpoint]
    page_durable,   \* [Pages -> 0..MaxCheckpoint]
    page_pending,   \* [Pages -> 0..MaxCheckpoint]
    synced_id,      \* Highest checkpoint_id whose page writes were synced before commit
    committed,      \* In-memory State.checkpoint_id
    durable_ack,    \* Ghost: highest checkpoint_id acknowledged to callers
    phase           \* "idle" | "pages_written" | "pages_synced" | "copy_written" | "crashed"

vars == <<copy, pending_copy, page_durable, page_pending, synced_id, committed, durable_ack, phase>>

\* --- Helpers ---

Slot(id) == id % 2

IntactSlots == { s \in {0, 1} : copy[s].status = "intact" }

SelectedId ==
    IF copy[0].status = "intact" /\ copy[1].status = "intact" THEN
        IF copy[1].id > copy[0].id THEN copy[1].id ELSE copy[0].id
    ELSE IF copy[0].status = "intact" THEN
        copy[0].id
    ELSE
        copy[1].id

\* --- Initial State ---

Init ==
    /\ copy = [s \in {0, 1} |-> [status |-> "intact", id |-> 0]]
    /\ pending_copy = "none"
    /\ page_durable = [p \in Pages |-> 0]
    /\ page_pending = [p \in Pages |-> 0]
    /\ synced_id = 0
    /\ committed = 0
    /\ durable_ack = 0
    /\ phase = "idle"

\* --- Actions ---

\* 1. Write a new page version for the upcoming checkpoint (unsynced).
WritePage(p) ==
    /\ phase \in {"idle", "pages_written"}
    /\ committed < MaxCheckpoint
    /\ page_pending' = [page_pending EXCEPT ![p] = committed + 1]
    /\ phase' = "pages_written"
    /\ UNCHANGED <<copy, pending_copy, page_durable, synced_id, committed, durable_ack>>

\* 2. Sync all pending page writes to durable storage before committing.
SyncPages ==
    /\ phase \in {"idle", "pages_written"}
    /\ committed < MaxCheckpoint
    /\ page_durable' = page_pending
    /\ synced_id' = committed + 1
    /\ phase' = "pages_synced"
    /\ UNCHANGED <<copy, pending_copy, page_pending, committed, durable_ack>>

\* 3. Write the next superblock copy into slot (committed + 1) % 2 (unsynced).
WriteSuperblock ==
    /\ phase = "pages_synced"
    /\ LET nextId == committed + 1 IN
       pending_copy' = [slot |-> Slot(nextId), id |-> nextId]
    /\ phase' = "copy_written"
    /\ UNCHANGED <<copy, page_durable, page_pending, synced_id, committed, durable_ack>>

\* 4. Sync the written superblock copy and acknowledge the new checkpoint.
SyncSuperblock ==
    /\ phase = "copy_written"
    /\ copy' = [copy EXCEPT ![pending_copy.slot] = [status |-> "intact", id |-> pending_copy.id]]
    /\ committed' = pending_copy.id
    /\ durable_ack' = pending_copy.id
    /\ pending_copy' = "none"
    /\ phase' = "idle"
    /\ UNCHANGED <<page_durable, page_pending, synced_id>>

\* 5. Crash at any step: unsynced pages drop or land; unsynced superblock copy
\*    drops, tears, or lands intact.
Crash ==
    /\ phase \in {"idle", "pages_written", "pages_synced", "copy_written"}
    /\ \E landed \in SUBSET Pages :
        LET newDurable == [p \in Pages |-> IF p \in landed THEN page_pending[p] ELSE page_durable[p]] IN
        /\ page_durable' = newDurable
        /\ page_pending' = newDurable
        /\ IF phase # "copy_written" THEN
               copy' = copy
           ELSE
               \E outcome \in {"drop", "tear", "land"} :
                   copy' =
                       CASE outcome = "drop" -> copy
                         [] outcome = "tear" ->
                                [copy EXCEPT ![pending_copy.slot] = [status |-> "torn", id |-> 0]]
                         [] outcome = "land" ->
                                [copy EXCEPT ![pending_copy.slot] = [status |-> "intact", id |-> pending_copy.id]]
        /\ pending_copy' = "none"
        /\ phase' = "crashed"
        /\ UNCHANGED <<synced_id, committed, durable_ack>>

\* 6. Reopen selects the higher intact superblock copy.
Reopen ==
    /\ phase = "crashed"
    /\ committed' = SelectedId
    /\ phase' = "idle"
    /\ UNCHANGED <<copy, pending_copy, page_durable, page_pending, synced_id, durable_ack>>

Next ==
    \/ \E p \in Pages : WritePage(p)
    \/ SyncPages
    \/ WriteSuperblock
    \/ SyncSuperblock
    \/ Crash
    \/ Reopen

Spec == Init /\ [][Next]_vars

\* --- Safety Invariants ---

\* 1. At least one superblock copy is always intact; select never returns NoSuperblock.
AlwaysOneIntact ==
    IntactSlots # {}

\* 2. An in-flight superblock write never targets the sole intact copy.
SlotSafety ==
    phase = "copy_written" => copy[1 - pending_copy.slot].status = "intact"

\* 3. Selected checkpoint never regresses below an acknowledged commit.
MonotonicCommit ==
    SelectedId >= durable_ack

\* 4. Every selected superblock references only synced pages.
CommittedPagesSynced ==
    SelectedId <= synced_id
=============================================================================
