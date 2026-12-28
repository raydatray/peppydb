//! A BF-Tree of fenced base leaves over a page store.
//!
//! The tree routes through [`InnerNode`]s to fenced leaf [`LeafNode`]s. It starts
//! as one unbounded leaf; the first leaf split creates the first inner node.
//! Every leaf is at the same depth and has its own reader-writer lock. Writes
//! buffer blindly into the leaf's in-memory mini-page, which merges into the
//! base page in the store when full or on a checkpoint.
//!
//! ```
//! use bf_tree::{Tree, TreeConfig};
//!
//! let tree = Tree::in_memory(TreeConfig::default()).unwrap();
//! for i in 0..1000u32 {
//!     tree.put(&i.to_be_bytes(), b"value").unwrap();
//! }
//! tree.put(&7u32.to_be_bytes(), b"new").unwrap();
//! assert_eq!(tree.get(&7u32.to_be_bytes()), Ok(Some(b"new".to_vec())));
//! tree.remove(&8u32.to_be_bytes()).unwrap();
//! assert_eq!(tree.get(&8u32.to_be_bytes()), Ok(None));
//! assert!(tree.height() > 1);
//!
//! // Scans yield owned `Result`s, because moving to the next leaf may load it.
//! let keys: Vec<_> = tree
//!     .range(Some(&5u32.to_be_bytes()), Some(&10u32.to_be_bytes()))
//!     .unwrap()
//!     .map(|record| record.map(|(key, _)| key))
//!     .collect::<Result<_, _>>()
//!     .unwrap();
//! assert_eq!(keys.len(), 4);
//! assert_eq!(tree.iter().count(), 999);
//! ```

use std::collections::HashMap;

use bf_tree_circular_buffer::CircularBuffer;
use bf_tree_inner_node::{HEADER_BYTES, InnerNode, entry_size};
use bf_tree_leaf_node::{Fence, Fences, LeafNode};
use bf_tree_mini_page::SizeClasses;
use bf_tree_node_id::ChildRef;
use bf_tree_node_table::{NodeTable, NodeTableError};
use bf_tree_store::AlignedBuf;
use bf_tree_sync::Mutex;
use bf_tree_sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use zerocopy::FromBytes;

// Types from the internal crates that appear in this crate's public API, so
// that callers need no other dependency. Other items stay internal.
pub use bf_tree_inner_node::InnerError;
pub use bf_tree_leaf_node::LeafError;
pub use bf_tree_node_id::LeafId;
pub use bf_tree_store::{PageNumber, PageStore, State, StoreError, Superblock};
pub use bf_tree_store_file::{FileStore, Io};
pub use bf_tree_store_mem::MemStore;
#[cfg(any(test, feature = "sim"))]
pub use bf_tree_store_sim::{CommitFault, SimImage, SimStore, WriteCrash};

mod apply;
mod evict;
mod inner;
mod inner_frames;
#[cfg(test)]
mod invariants;
mod leaf_frames;
mod maintain;
mod open;
mod policy;
mod read;
mod scan;
mod snapshot;
mod write;

pub use apply::{CommitPoint, Entry, Log, LogError, Op};
use inner::Inner;
#[cfg(test)]
pub use invariants::InvariantError;
use leaf_frames::{LeafFrames, Locked, Residency, with_scratch};
use policy::Policy;
pub use scan::Scan;

/// Node capacities and the key and value limits they must support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeConfig {
    /// Leaf page capacity: a multiple of 64 up to 4096 bytes; the admission
    /// rule requires at least 128.
    pub leaf_capacity: usize,
    /// Inner node capacity, with the same rule.
    pub inner_capacity: usize,
    /// Largest accepted key length; at least 1.
    pub max_key_len: usize,
    /// Largest accepted value length; may be 0.
    pub max_value_len: usize,
    /// Circular-buffer budget for mini-pages, in bytes. A power of two, at
    /// least `2 * (leaf_capacity + 8)`. A runtime setting: the superblock
    /// does not record it.
    pub circular_buffer_bytes: usize,
    /// Share of the circular buffer, in percent, nearest the head in which
    /// an accessed block is copied to the tail instead of being left for
    /// eviction. 0 disables relocation; values near 100 relocate on almost
    /// every access and tombstone almost every freed block. A runtime
    /// setting.
    pub second_chance_percent: u8,
    /// A write-driven merge keeps the merged page in the circular buffer as
    /// a full page, if one fits without eviction. A runtime setting.
    pub write_load_full_page: bool,
    /// Chance, in percent, that a read served by the base page leaves
    /// something behind: a cached record, or the whole page. Default 20.
    pub read_promotion_percent: u8,
    /// Chance, in percent, that a scan over a leaf with no buffered state
    /// keeps its page in the circular buffer. Default 20.
    pub scan_promotion_percent: u8,
    /// A promoting read caches the record (`true`) or keeps the whole page.
    /// Default `true`.
    pub read_record_cache: bool,
    /// Seed of the promotion rolls.
    pub policy_seed: u64,
    /// What writes do after a failed sync or commit; checkpoints always fail
    /// then. A runtime setting. Default: reject writes.
    pub on_store_failure: StoreFailurePolicy,
}

/// What writes do after a failed sync or commit (plan 0018).
///
/// After a failed sync, the operating system may have dropped dirty pages,
/// and a later sync can report success without them. So a later commit
/// could name pages that never reached the disk: every later checkpoint
/// fails until the tree is reopened, whatever the policy. Reads continue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StoreFailurePolicy {
    /// Writes return `TreeError::StoreFailed`. Fail-stop: with checkpoints
    /// as the only durability, no later write could become durable, and a
    /// log could never be truncated.
    #[default]
    RejectWrites,
    /// Writes continue, for deployments whose durability comes from a log:
    /// the tree keeps serving until it is restarted.
    AcceptWrites,
}

/// The default second-chance share, 10 percent, as upstream.
pub const DEFAULT_SECOND_CHANCE_PERCENT: u8 = 10;

/// The default circular-buffer budget, 32 MiB.
pub const DEFAULT_CIRCULAR_BUFFER_BYTES: usize = 32 << 20;

impl Default for TreeConfig {
    /// 4096-byte nodes, 64-byte keys, 1024-byte values, a 32 MiB circular
    /// buffer, and a 10 percent second-chance region.
    fn default() -> Self {
        Self {
            leaf_capacity: 4096,
            inner_capacity: 4096,
            max_key_len: 64,
            max_value_len: 1024,
            circular_buffer_bytes: DEFAULT_CIRCULAR_BUFFER_BYTES,
            second_chance_percent: DEFAULT_SECOND_CHANCE_PERCENT,
            write_load_full_page: true,
            read_promotion_percent: 20,
            scan_promotion_percent: 20,
            read_record_cache: true,
            policy_seed: 0x5eed,
            on_store_failure: StoreFailurePolicy::RejectWrites,
        }
    }
}

impl TreeConfig {
    /// Check the capacities and the admission rule that lets every split succeed.
    ///
    /// With leaf capacity `L`, inner capacity `I`, key limit `K`, and value limit
    /// `V`, the rule requires a mini-page ladder, whose largest class
    /// `M = floor64(L - 5K - V - 24)` must be at least 64 and hold a maximum
    /// record (`32 + 8 + K + V <= M`); every leaf split comes from merging a
    /// mini-page, and this `M` makes one two-way split always absorb that
    /// merge. Inner nodes need `16 + max(K - 4, 0) <= (I - 16) / 2`, and the
    /// circular-buffer budget must be valid.
    pub fn validate(&self) -> Result<(), TreeError> {
        LeafNode::check_capacity(self.leaf_capacity)
            .map_err(|_| TreeError::InvalidConfig("leaf capacity is not a valid page capacity"))?;

        InnerNode::check_capacity(self.inner_capacity).map_err(|_| {
            TreeError::InvalidConfig("inner capacity is not a valid inner-node capacity")
        })?;

        if self.inner_capacity > self.leaf_capacity {
            return Err(TreeError::InvalidConfig(
                "inner capacity must not exceed leaf capacity",
            ));
        }

        if self.max_key_len == 0 {
            return Err(TreeError::InvalidConfig(
                "maximum key length must be at least 1",
            ));
        }

        // The ladder bounds K and V by the leaf capacity, with checked
        // arithmetic, so it runs before the inner-node rule's sums.
        let classes = self.size_classes()?;

        if entry_size(self.max_key_len) > (self.inner_capacity - HEADER_BYTES) / 2 {
            return Err(TreeError::InvalidConfig(
                "inner capacity must hold two maximum-length separators",
            ));
        }

        if self.read_promotion_percent > 100 {
            return Err(TreeError::InvalidConfig(
                "read_promotion_percent must be at most 100",
            ));
        }
        if self.scan_promotion_percent > 100 {
            return Err(TreeError::InvalidConfig(
                "scan_promotion_percent must be at most 100",
            ));
        }
        if self.second_chance_percent > 100 {
            return Err(TreeError::InvalidConfig(
                "second_chance_percent must be at most 100",
            ));
        }
        CircularBuffer::validate(
            self.circular_buffer_bytes,
            &self.buffer_classes(&classes),
            u32::from(self.second_chance_percent),
        )
        .map_err(|_| {
            TreeError::InvalidConfig(
                "circular_buffer_bytes must be a power of two of at least 2 * (leaf_capacity + 8)",
            )
        })?;

        Ok(())
    }

    /// The mini-page size-class ladder these limits allow.
    pub(crate) fn size_classes(&self) -> Result<SizeClasses, TreeError> {
        SizeClasses::derive(self.leaf_capacity, self.max_key_len, self.max_value_len)
            .map_err(|error| TreeError::InvalidConfig(error.0))
    }

    /// The circular buffer's classes: the mini-page ladder, then the leaf
    /// page size for full-page blocks (plan 0015).
    pub(crate) fn buffer_classes(&self, classes: &SizeClasses) -> Vec<usize> {
        let mut all = classes.as_slice().to_vec();
        if all.last() != Some(&self.leaf_capacity) {
            all.push(self.leaf_capacity);
        }
        all
    }
}

/// The superblock a store must carry to hold leaves of this configuration.
///
/// These are `From` conversions, not inherent methods on `Superblock`, so that
/// they can live with `TreeConfig` when the store has its own crate.
impl From<&TreeConfig> for Superblock {
    fn from(config: &TreeConfig) -> Self {
        Self {
            page_size: config.leaf_capacity,
            inner_capacity: config.inner_capacity,
            max_key_len: config.max_key_len,
            max_value_len: config.max_value_len,
        }
    }
}

/// The configuration recorded in a superblock.
/// Runtime settings, such as the circular-buffer budget, take their defaults.
impl From<&Superblock> for TreeConfig {
    fn from(superblock: &Superblock) -> Self {
        Self {
            leaf_capacity: superblock.page_size,
            inner_capacity: superblock.inner_capacity,
            max_key_len: superblock.max_key_len,
            max_value_len: superblock.max_value_len,
            circular_buffer_bytes: DEFAULT_CIRCULAR_BUFFER_BYTES,
            second_chance_percent: DEFAULT_SECOND_CHANCE_PERCENT,
            write_load_full_page: true,
            read_promotion_percent: 20,
            scan_promotion_percent: 20,
            read_record_cache: true,
            policy_seed: 0x5eed,
            on_store_failure: StoreFailurePolicy::RejectWrites,
        }
    }
}

/// A rejected tree operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TreeError {
    #[error("invalid tree configuration: {0}")]
    InvalidConfig(&'static str),
    #[error("key must not be empty")]
    EmptyKey,
    #[error("key exceeds the configured maximum length")]
    KeyTooLarge,
    #[error("value exceeds the configured maximum length")]
    ValueTooLarge,
    #[error("range start must not exceed its end")]
    InvalidRange,
    /// The page store failed.
    #[error("page store error: {0}")]
    Store(#[from] StoreError),
    /// The store cannot hold this tree: its superblock or contents disagree
    /// with the requested operation.
    #[error("invalid store: {0}")]
    InvalidStore(&'static str),
    /// A leaf reached by routing is not an allocated, live leaf. This
    /// indicates a tree bug or an inconsistent store.
    #[error("leaf {} is not allocated", .0.raw())]
    UnknownLeaf(LeafId),
    /// Stored leaf bytes failed validation when loaded.
    #[error("leaf {} is corrupt: {reason}", id.raw())]
    CorruptLeaf { id: LeafId, reason: &'static str },
    /// A stored page failed its checksum or validation on open.
    #[error("page {} is corrupt: {reason}", page_number.raw())]
    CorruptPage {
        page_number: PageNumber,
        reason: &'static str,
    },
    /// The tree has as many leaves as a stored page's 32-bit leaf stamp can
    /// name.
    #[error("the tree has the most leaves a page header can name")]
    TooManyLeaves,
    /// A leaf operation failed unexpectedly. This indicates a tree bug.
    #[error("internal leaf error: {0}")]
    Leaf(#[from] LeafError),
    /// An inner-node operation failed unexpectedly. This indicates a tree bug.
    #[error("internal inner-node error: {0}")]
    Inner(#[from] InnerError),
    /// The log failed: in `Log::append`, or in a checkpoint's pre-commit
    /// hook. Kept apart from store errors, so a log failure never looks like
    /// tree-file damage.
    #[error("log error: {0}")]
    Log(LogError),
    /// An entry's sequence is not above the applied watermark.
    #[error("entry sequence {seq} is not above the applied watermark {applied}")]
    SequenceOrder { seq: u64, applied: u64 },
    /// Internal and external sequences were mixed in one process: `put` or
    /// `remove` after `apply` or a logged write, or the reverse.
    #[error("internal and external sequences cannot be mixed in one process")]
    MixedSequencing,
    /// Writing a snapshot's output failed. Kept apart from store errors.
    #[error("snapshot output error: {kind}")]
    SnapshotOutput {
        kind: std::io::ErrorKind,
        code: Option<i32>,
    },
    /// An earlier sync or commit failed, so no checkpoint can be trusted
    /// until the tree is reopened.
    #[error("an earlier sync or commit failed; reopen the tree")]
    CheckpointFailed,
    /// An earlier sync or commit failed and the configuration rejects writes
    /// until the tree is reopened.
    #[error("the store failed; writes are rejected until the tree is reopened")]
    StoreFailed,
}

impl From<NodeTableError> for TreeError {
    fn from(error: NodeTableError) -> Self {
        match error {
            NodeTableError::Store(store) => Self::Store(store),
            NodeTableError::Corrupt(reason) => Self::InvalidStore(reason),
        }
    }
}

/// On-disk shadow-paged `LeafTable` and `InnerTable` trackers owned by
/// [`Tree::checkpointing`].
#[derive(Debug)]
struct PersistedTables {
    leaves: NodeTable,
    inners: NodeTable,
    /// RAM address book for `InnerId -> Option<PageNumber>` so rewriting a
    /// dirty `InnerTable` chunk never reads the old chunk back from disk.
    inner_pages: Vec<Option<PageNumber>>,
}

impl PersistedTables {
    fn empty(page_size: usize) -> Self {
        Self {
            leaves: NodeTable::empty(page_size),
            inners: NodeTable::empty(page_size),
            inner_pages: Vec::new(),
        }
    }
}

/// An ordered map from nonempty byte keys to byte values, shared between
/// threads.
///
/// Leaves live in a [`PageStore`] behind a leaf mapping table with one
/// reader-writer lock per leaf. Inner nodes stay in memory, in version-locked
/// frames that readers never lock, and checkpoints persist the ones that
/// changed. Every operation takes `&self`.
///
/// Lock order: a thread acquires waitable locks only in this order, so no
/// cycle of waits can form.
///
/// 0. `checkpointing`, taken first and only by a checkpoint, which holds no
///    other lock then.
/// 1. Leaf locks: at most one reachable leaf, plus a split's fresh right
///    leaf, which no other thread can reach.
/// 2. The write-through gate: shared by each write-through and across
///    `write_through_locked` + `Inner::install` on splits; exclusive only in
///    the checkpoint's cut snapshot, with no leaf or frame lock held.
/// 3. Frame write locks, bottom-up by level, taken only by `Inner::install`
///    under `gate.read()` while holding the split's leaf locks.
/// 4. `root_grow`, only while holding the current root's lock.
/// 5. Store locks: a store's page free list, which may in turn take the
///    locks below.
/// 6. Innermost locks: the circular-buffer mutex, the superseded-page
///    list, the dirty-frame map, a memory store page's mutex, and table
///    growth. Nothing is acquired while one is held.
///
/// Readers take no frame lock and no `root_grow`, and hold at most one leaf
/// S lock. Scans release a leaf before locking the next; eviction and
/// `make_room` run with no leaf lock.
#[derive(Debug)]
pub struct Tree {
    config: TreeConfig,
    inner: Inner,
    leaves: LeafFrames,
    policy: Policy,
    /// A sync or commit failed; see [`StoreFailurePolicy`].
    store_failed: AtomicBool,
    /// One checkpoint at a time; also guards the shadow-paged table trackers.
    checkpointing: Mutex<PersistedTables>,
    /// Every write with a sequence at or below this has been applied.
    /// Advanced with `fetch_max` after the leaf lock is released.
    applied: AtomicU64,
    /// The highest sequence assigned; `put` and `remove` draw from it.
    last_seq: AtomicU64,
    /// The latched [`apply::Sequencing`], as a `u8`.
    sequencing: AtomicU8,
}

// Compile-time check: a tree and its scans can be shared between threads.
const _: fn() = || {
    fn shared<T: Send + Sync>() {}
    shared::<Tree>();
    shared::<Scan<'static>>();
};

impl Tree {
    /// Validate `config` and create an empty tree on a [`MemStore`]: one
    /// unbounded leaf, nothing persisted.
    ///
    /// This is for tests, scratch state, and other non-durable use. A
    /// durable tree takes a store through [`Tree::create`].
    pub fn in_memory(config: TreeConfig) -> Result<Self, TreeError> {
        config.validate()?;

        let store = MemStore::new(Superblock::from(&config))?;
        Self::with_store(config, Box::new(store))
    }

    /// Validate `config` and create an empty tree on an empty `store` whose
    /// superblock was built from the same configuration.
    ///
    /// The first leaf is written and committed at once, so the store reopens
    /// as an empty tree.
    pub fn create(config: TreeConfig, store: Box<dyn PageStore>) -> Result<Self, TreeError> {
        config.validate()?;
        if *store.superblock() != Superblock::from(&config) {
            return Err(TreeError::InvalidStore(
                "store superblock differs from the configuration",
            ));
        }
        if store.page_count() != 0 || store.state() != State::default() {
            return Err(TreeError::InvalidStore("store already holds pages"));
        }

        Self::with_store(config, store)
    }

    /// Make every write applied before this call durable as one atomic
    /// commit, and return the committed [`State`].
    ///
    /// The checkpoint reads the applied watermark `N`, merges every buffered
    /// mini-page and writes back every dirty full page, one leaf at a time,
    /// then reads the write watermark `W`, syncs, and commits both. Writers
    /// keep running: a write that returned before the call has a sequence at
    /// most `N` and is in the commit; later writes may be in it too. A
    /// reopen selects exactly the committed image. Must not be called with a
    /// leaf lock held, for example from a scan visitor.
    ///
    /// After a failed sync or commit, every later checkpoint returns
    /// [`TreeError::CheckpointFailed`] until the tree is reopened.
    pub fn checkpoint(&self) -> Result<State, TreeError> {
        self.checkpoint_with(|_| Ok(()))
    }

    /// [`Tree::checkpoint`] with a hook that runs after the store sync and
    /// before the commit, given what the checkpoint is about to commit.
    ///
    /// The checkpoint is fuzzy: pages can hold effects above the applied
    /// watermark, whose log records may not be durable yet. A WAL's hook
    /// syncs the log through [`CommitPoint::captured_seq`], so no committed
    /// effect lacks a durable record. A hook error aborts the checkpoint:
    /// nothing is committed or freed, the store-failed flag is not set, and
    /// a later checkpoint retries. The hook holds the checkpoint mutex and
    /// must not call `checkpoint`.
    pub fn checkpoint_with(
        &self,
        before_commit: impl FnOnce(CommitPoint) -> Result<(), LogError>,
    ) -> Result<State, TreeError> {
        let mut tables = self.checkpointing.lock();
        if self.store_failed() {
            return Err(TreeError::CheckpointFailed);
        }
        let applied = self.applied.load(Ordering::Acquire);
        // The bound is re-read on every step: a split during the pass can
        // add a leaf that holds a record at or below `applied`.
        let mut index = 0;
        while index < self.leaves.len() {
            let id = LeafId::from_index(index);
            index += 1;
            let Some(mut leaf) = self.leaves.write_if_live(id) else {
                continue;
            };
            match leaf.residency() {
                // A split's right guard drops before the left guard.
                Residency::Mini(_) => {
                    with_scratch(|scratch| self.merge_leaf(&mut leaf, scratch).map(drop))?;
                }
                Residency::Full(_) => self.leaves.write_back(&mut leaf)?,
                Residency::Base => {}
            }
        }
        self.commit_written(&mut tables, applied, before_commit)
    }

    /// Every write with a sequence at or below this has been applied.
    pub fn applied_seq(&self) -> u64 {
        self.applied.load(Ordering::Acquire)
    }

    /// The last committed state: what a reopen would select.
    pub fn committed(&self) -> State {
        self.leaves.store().state()
    }

    /// Snapshot a consistent cut under `gate.write()` (only the dirty chunks
    /// and frames, with no scan of the clean ones), shadow-write dirty inner nodes and
    /// `NodeTable` chunks, sync, run the pre-commit hook, commit the
    /// superblock, and reclaim superseded pages (respecting `FreePin`).
    ///
    /// Modeled by `CheckpointCut`, `CheckpointFlushClean`, `CheckpointFlushDirty`,
    /// `CheckpointCommit`, `CheckpointAbort`, and `Reclaim` in `spec/Checkpoint.tla`.
    fn commit_written(
        &self,
        tables: &mut PersistedTables,
        applied: u64,
        before_commit: impl FnOnce(CommitPoint) -> Result<(), LogError>,
    ) -> Result<State, TreeError> {
        // Every effect in a page at or below `W` entered `last_seq` before it
        // was applied, and the gate waits for every write-through and split
        // install at or below `W`; so `(root, leaf_chunk_snap, dirty_frames)`
        // form a consistent tree cut.
        let (
            written,
            (captured, root, leaf_len, dirty_leaf_chunks, leaf_chunk_snap, dirty_frames, inner_len),
        ) = self.leaves.write_watermark_with(|| {
            let leaf_len = self.leaves.page_len();
            let dirty_leaf_chunks = self.leaves.dirty_chunks();
            let required = tables.leaves.required_chunks(leaf_len, &dirty_leaf_chunks);
            let leaf_chunk_snap = self.leaves.snapshot_chunks(&required, leaf_len);
            (
                self.last_seq.load(Ordering::Acquire),
                self.inner.root_raw(),
                leaf_len,
                dirty_leaf_chunks,
                leaf_chunk_snap,
                self.inner.dirty_frames(),
                self.inner.len(),
            )
        });

        let store = self.leaves.store();
        let page_size = store.page_size();
        let inner_cap = self.config.inner_capacity;

        // Shadow-write only the dirty inner nodes.
        let mut new_inner_writes = Vec::with_capacity(dirty_frames.len());
        let mut replaced_inners = Vec::new();
        for &(inner_id, ver, ref image) in &dirty_frames {
            let mut buf = AlignedBuf::zeroed(page_size);
            buf.as_mut_slice()[..inner_cap].copy_from_slice(&image.bytes()[..inner_cap]);
            let node = InnerNode::mut_from_bytes(&mut buf.as_mut_slice()[..inner_cap])
                .expect("inner_capacity holds header");
            node.seal(inner_id)?;
            let page = store.alloc()?;
            if let Some(old) = tables.inner_pages.get(inner_id.index()).copied().flatten() {
                replaced_inners.push(old);
            }
            new_inner_writes.push((inner_id, ver, page, buf));
        }
        if !new_inner_writes.is_empty() {
            let batch: Vec<(PageNumber, &[u8])> = new_inner_writes
                .iter()
                .map(|(_, _, page, buf)| (*page, buf.as_slice()))
                .collect();
            self.durable(|| Ok(store.write_batch(&batch)?))?;
        }

        // Flush both NodeTables using O(dirty) sparse overlays (zero full-table clone).
        let leaf_fanout = tables.leaves.fanout();
        let pending_leaves = self.durable(|| {
            Ok(tables
                .leaves
                .flush(store, leaf_len, &dirty_leaf_chunks, |id| {
                    leaf_chunk_snap[&(id / leaf_fanout)][id % leaf_fanout]
                })?)
        })?;

        let inner_fanout = tables.inners.fanout();
        let mut new_inner_map = HashMap::with_capacity(new_inner_writes.len());
        let mut dirty_inner_chunks = Vec::with_capacity(new_inner_writes.len());
        for &(inner_id, _, page, _) in &new_inner_writes {
            new_inner_map.insert(inner_id.index(), page);
            dirty_inner_chunks.push(inner_id.index() / inner_fanout);
        }
        let pending_inners = self.durable(|| {
            Ok(tables
                .inners
                .flush(store, inner_len, &dirty_inner_chunks, |id| {
                    new_inner_map
                        .get(&id)
                        .copied()
                        .or_else(|| tables.inner_pages.get(id).copied().flatten())
                })?)
        })?;

        self.durable(|| self.leaves.sync())?;
        if let Err(error) = before_commit(CommitPoint {
            applied_seq: applied,
            captured_seq: captured.max(applied),
        }) {
            // Leave the committed state intact and free nothing now; queue the
            // unreferenced shadow pages so a later committed checkpoint reclaims them.
            self.leaves.record_superseded(
                new_inner_writes
                    .iter()
                    .map(|&(_, _, page, _)| page)
                    .chain(pending_leaves.written())
                    .chain(pending_inners.written()),
                written,
            );
            return Err(TreeError::Log(error));
        }

        let current = store.state();
        let next = State {
            checkpoint_id: current.checkpoint_id + 1,
            applied_seq: applied,
            write_seq: written,
            root,
            inner_table_root: pending_inners.root,
            leaf_table_root: pending_leaves.root,
        };
        self.durable(|| Ok(store.commit(&next)?))?;

        // Commit succeeded: apply table deltas, mark persisted frames, and free
        // superseded leaf, inner, and table pages (respecting FreePin).
        self.leaves.record_superseded(
            replaced_inners
                .into_iter()
                .chain(tables.leaves.replaced_by(&pending_leaves))
                .chain(tables.inners.replaced_by(&pending_inners)),
            written,
        );
        tables.leaves.apply(pending_leaves);
        tables.inners.apply(pending_inners);
        tables.inner_pages.resize(inner_len, None);
        for &(inner_id, ver, page, _) in &new_inner_writes {
            tables.inner_pages[inner_id.index()] = Some(page);
            self.inner.mark_persisted(inner_id, ver);
        }
        self.leaves.clear_dirty_chunks_through(written);
        let covered = self.leaves.take_superseded_through(written);
        self.leaves.free_pages(covered)?;
        Ok(next)
    }

    /// Number of leaves holding a mini-page: an O(leaves) diagnostic.
    pub fn buffered_leaves(&self) -> usize {
        self.leaves.buffered()
    }

    /// Bytes in use in the circular buffer, dead blocks the head has not
    /// passed included.
    pub fn circular_buffer_used(&self) -> usize {
        self.leaves.circular_buffer.used()
    }

    /// Number of inner nodes.
    pub fn inner_count(&self) -> usize {
        self.inner.len()
    }

    /// Number of leaf IDs, live leaves and holes.
    pub fn leaf_count(&self) -> usize {
        self.leaves.len()
    }

    /// The store that holds the leaves.
    pub fn store(&self) -> &dyn PageStore {
        self.leaves.store()
    }

    /// Close the tree and return its store, for example to reopen it with
    /// [`Tree::open`]. Uncommitted writes are lost; call [`Tree::checkpoint`] first
    /// to keep them and make them durable.
    pub fn into_store(self) -> Box<dyn PageStore> {
        self.leaves.into_store()
    }

    /// Build an empty tree on an empty store that already describes `config`.
    fn with_store(config: TreeConfig, store: Box<dyn PageStore>) -> Result<Self, TreeError> {
        let leaves = LeafFrames::for_config(store, [], &config)?;
        let unbounded = Fences {
            lower: Fence::Unbounded,
            upper: Fence::Unbounded,
        };
        let root = {
            let leaf = leaves.alloc()?;
            let mut bytes = bf_tree_store::AlignedBuf::zeroed(config.leaf_capacity);
            LeafNode::init_with_fences(&mut bytes, unbounded)?;
            leaves.write_through(&mut [(leaf.id(), &mut bytes)])?;
            leaf.id()
        };

        let tables = PersistedTables::empty(config.leaf_capacity);
        let tree = Self::assemble(
            config,
            Inner::new(config.inner_capacity, ChildRef::Leaf(root)),
            leaves,
            tables,
        );
        // Commit the empty tree, so that a store that is created and never
        // checkpointed reopens as an empty tree.
        let mut tables = tree.checkpointing.lock();
        tree.commit_written(&mut tables, 0, |_| Ok(()))?;
        drop(tables);
        Ok(tree)
    }

    fn assemble(
        config: TreeConfig,
        inner: Inner,
        leaves: LeafFrames,
        tables: PersistedTables,
    ) -> Self {
        Self {
            config,
            inner,
            leaves,
            policy: Policy::new(config.policy_seed),
            store_failed: AtomicBool::new(false),
            checkpointing: Mutex::new(tables),
            applied: AtomicU64::new(0),
            last_seq: AtomicU64::new(0),
            sequencing: AtomicU8::new(apply::Sequencing::Unset as u8),
        }
    }

    /// Whether a page write, sync, or commit failed since the tree was
    /// opened. Checkpoints then fail, and writes follow
    /// [`TreeConfig::on_store_failure`], until the tree is reopened.
    pub fn store_failed(&self) -> bool {
        self.store_failed.load(Ordering::Acquire) || self.leaves.write_failed()
    }

    /// Reject a write after a store failure, if the configuration says so.
    fn check_store(&self) -> Result<(), TreeError> {
        let reject = self.config.on_store_failure == StoreFailurePolicy::RejectWrites;
        if reject && self.store_failed() {
            return Err(TreeError::StoreFailed);
        }
        Ok(())
    }

    /// Run a sync or commit, and remember a failure.
    fn durable<T>(&self, step: impl FnOnce() -> Result<T, TreeError>) -> Result<T, TreeError> {
        step().inspect_err(|_| self.store_failed.store(true, Ordering::Release))
    }

    /// The validated configuration.
    pub fn config(&self) -> &TreeConfig {
        &self.config
    }

    /// Reject keys outside the configured limits.
    fn check_key(&self, key: &[u8]) -> Result<(), TreeError> {
        if key.is_empty() {
            return Err(TreeError::EmptyKey);
        }
        if key.len() > self.config.max_key_len {
            return Err(TreeError::KeyTooLarge);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests;
