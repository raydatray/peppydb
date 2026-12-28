use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

use super::{TreeConfig, TreeError};
use bf_tree_circular_buffer::{Block, CircularBuffer, Kind, Victim};
use bf_tree_leaf_node::{LeafError, LeafNode, RecordState};
use bf_tree_mini_page::{Apply, MiniPage, MiniPageMut, SizeClasses};
use bf_tree_node_id::LeafId;
use bf_tree_node_table::slots_per_page;
use bf_tree_store::{PageNumber, PageStore};
use bf_tree_sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use bf_tree_sync::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard, Table};

/// Raw page number for "no stored page".
const NO_PAGE: u64 = u64::MAX;

/// The leaf mapping table: one reader-writer lock per stable [`LeafId`].
///
/// The lock is the paper's per-leaf reader-writer lock (§3.3). It covers the
/// entry and the leaf's base page in the store: every base write happens
/// under the exclusive lock, so a base page read under the shared lock is
/// consistent. Base pages are not resident: an access loads one into a
/// thread-local scratch buffer. A leaf's mini-page, if any, lives in the
/// circular buffer and is reached through its entry.
///
/// A leaf's base page lives at a page number that `pages` records;
/// the stored page names its leaf in its header (plan 0017).
#[derive(Debug)]
pub(super) struct LeafFrames {
    store: Box<dyn PageStore>,
    entries: Table<RwLock<LeafEntry>>,
    /// Page number of each leaf's stored page, or `NO_PAGE`. Written under
    /// the leaf's exclusive lock; read under either lock. Beside `entries`,
    /// not in `LeafEntry`, to keep the entry within a cache line.
    pages: Table<AtomicU64>,
    /// The next leaf ID. Leaf IDs are append-only within a process: holes
    /// are never reused.
    next: AtomicUsize,
    /// Last write sequence drawn. A stored page's `write_seq` is the value
    /// its write-through drew (plan 0018).
    write_seq: AtomicU64,
    /// Held shared by every write-through for its whole duration; held
    /// exclusively by a checkpoint to read `write_seq` (and the tree's
    /// `last_seq`) with none in flight.
    gate: RwLock<()>,
    /// Pages that a later write of the same leaf replaced, each with the
    /// replacing write's sequence. Freed once a commit covers the sequence,
    /// and no snapshot pins frees. The pin count lives under the same
    /// mutex, so a free step either finished before a pin or sees it.
    superseded: Mutex<Superseded>,
    /// A page write failed. Its bytes may have landed anyway, so no later
    /// commit may cover its sequence; see `Tree::store_failed`.
    write_failed: AtomicBool,
    /// Every mini-page block. Its mutex is innermost: it may be taken under
    /// a leaf lock, and it never waits for one.
    pub(super) circular_buffer: CircularBuffer,
    pub(super) classes: SizeClasses,
    /// Number of `LeafId` entries per `LeafTable` chunk (`slots_per_page`).
    leaf_fanout: usize,
}

#[derive(Debug, Default)]
enum CachedBlock {
    #[default]
    None,
    Mini(Block),
    Full {
        block: Block,
        dirty: bool,
    },
}

impl CachedBlock {
    fn block(&self) -> Option<&Block> {
        match self {
            Self::None => None,
            Self::Mini(block) | Self::Full { block, .. } => Some(block),
        }
    }

    fn take(&mut self) -> Option<Block> {
        match std::mem::take(self) {
            Self::None => None,
            Self::Mini(block) | Self::Full { block, .. } => Some(block),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct LeafEntry {
    /// The ID names no leaf: a hole left by a leaf that was never written,
    /// or a discarded split half.
    freed: bool,
    /// A circular-buffer block holding this leaf's mini-page or cached full page.
    cached: CachedBlock,
    /// Changes (wrapping) on every block change: allocation, growth,
    /// relocation, merge, promotion. A read's hint applies only if it is
    /// unchanged.
    version: u32,
}

/// Outcome of [`LeafFrames::buffer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WriteOutcome {
    Buffered,
    /// Clean record (`Cache` or `Phantom`) was ignored because a dirty record
    /// already exists for the same key.
    SkippedDirty,
    /// No size class can hold the kept records together with the incoming
    /// record; the leaf's mini-page is unchanged and must merge first.
    NeedsMerge,
}

/// What a leaf holds in memory besides its base page in the store.
pub(super) enum Residency<'e> {
    Base,
    Mini(MiniPage<'e>),
    /// The circular buffer holds the complete leaf; it answers every key in
    /// the leaf's range.
    Full(&'e LeafNode),
}

impl LeafEntry {
    fn residency(&self) -> Residency<'_> {
        match &self.cached {
            CachedBlock::Mini(block) => {
                Residency::Mini(MiniPage::from_atomic(block.as_atomic_bytes()))
            }
            CachedBlock::Full { block, .. } => {
                Residency::Full(LeafNode::from_atomic(block.as_atomic_bytes()))
            }
            CachedBlock::None => Residency::Base,
        }
    }

    fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
    }
}

/// A leaf held under its shared lock.
pub(super) struct LeafRead<'m> {
    id: LeafId,
    entry: RwLockReadGuard<'m, LeafEntry>,
}

/// A leaf held under its exclusive lock.
pub(super) struct LeafWrite<'m> {
    id: LeafId,
    entry: RwLockWriteGuard<'m, LeafEntry>,
}

/// A held leaf lock, shared or exclusive. Base pages are read only through
/// one.
pub(super) trait Locked {
    fn id(&self) -> LeafId;
    fn residency(&self) -> Residency<'_>;
    fn version(&self) -> u32;
    /// The logical address of the leaf's block, if it has one.
    fn block_addr(&self) -> Option<usize>;
}

impl Locked for LeafRead<'_> {
    fn id(&self) -> LeafId {
        self.id
    }

    fn residency(&self) -> Residency<'_> {
        self.entry.residency()
    }

    fn version(&self) -> u32 {
        self.entry.version
    }

    fn block_addr(&self) -> Option<usize> {
        self.entry.cached.block().map(Block::addr)
    }
}

impl Locked for LeafWrite<'_> {
    fn id(&self) -> LeafId {
        self.id
    }

    fn residency(&self) -> Residency<'_> {
        self.entry.residency()
    }

    fn version(&self) -> u32 {
        self.entry.version
    }

    fn block_addr(&self) -> Option<usize> {
        self.entry.cached.block().map(Block::addr)
    }
}

impl LeafWrite<'_> {
    /// Move the mini-page's block out of the entry; no bytes move.
    /// Bumps the version: whatever goes back may be a different block.
    /// A full page is left in place, and `None` returned.
    pub(super) fn take_mini(&mut self) -> Option<Block> {
        self.entry.bump();
        match self.entry.cached {
            CachedBlock::Mini(_) => self.entry.cached.take(),
            CachedBlock::Full { .. } | CachedBlock::None => None,
        }
    }

    /// Move a full page's block and dirty flag out of the entry; the leaf
    /// becomes `Base`. `None` unless the leaf is `Full`.
    pub(super) fn take_full(&mut self) -> Option<(Block, bool)> {
        if !matches!(self.entry.cached, CachedBlock::Full { .. }) {
            return None;
        }
        self.entry.bump();
        match std::mem::take(&mut self.entry.cached) {
            CachedBlock::Full { block, dirty } => Some((block, dirty)),
            _ => unreachable!("checked above"),
        }
    }

    /// Make the leaf `Full` with `block`, which holds its complete page.
    pub(super) fn set_full(&mut self, block: Block, dirty: bool) {
        debug_assert!(matches!(self.entry.cached, CachedBlock::None));
        self.entry.bump();
        self.entry.cached = CachedBlock::Full { block, dirty };
    }

    /// The full page, for a direct write. Does not bump the version: no hint
    /// depends on a full page's content.
    pub(super) fn full_mut(&mut self) -> Option<&mut LeafNode> {
        match &mut self.entry.cached {
            CachedBlock::Full { block, .. } => Some(LeafNode::from_bytes_mut(block.as_mut())),
            CachedBlock::Mini(_) | CachedBlock::None => None,
        }
    }

    pub(super) fn mark_dirty(&mut self) {
        match &mut self.entry.cached {
            CachedBlock::Full { dirty, .. } => *dirty = true,
            _ => debug_assert!(false, "only a full page can be marked dirty"),
        }
    }

    #[cfg(test)]
    pub(super) fn is_dirty(&self) -> bool {
        matches!(self.entry.cached, CachedBlock::Full { dirty: true, .. })
    }

    /// Move a mini-page's block back into the entry.
    pub(super) fn put_mini(&mut self, mini: Option<Block>) {
        debug_assert!(matches!(self.entry.cached, CachedBlock::None));
        if let Some(block) = mini {
            self.entry.cached = CachedBlock::Mini(block);
        }
    }
}

impl LeafFrames {
    /// Map existing leaves without loading any of them: `pages[i]` is leaf
    /// `i`'s page number, or `None` for a hole.
    pub(super) fn new(
        store: Box<dyn PageStore>,
        pages: impl IntoIterator<Item = Option<PageNumber>>,
        circular_buffer: CircularBuffer,
        classes: SizeClasses,
    ) -> Self {
        let entries: Table<RwLock<LeafEntry>> = Table::new();
        let table: Table<AtomicU64> = Table::new();
        for (index, page) in pages.into_iter().enumerate() {
            entries.grow_to(index + 1);
            table.grow_to(index + 1);
            entries.get(index).expect("just grown").write().freed = page.is_none();
            table
                .get(index)
                .expect("just grown")
                .store(page.map_or(NO_PAGE, PageNumber::raw), Ordering::Relaxed);
        }

        let leaf_fanout = slots_per_page(store.page_size());
        Self {
            store,
            next: AtomicUsize::new(entries.len()),
            write_seq: AtomicU64::new(0),
            gate: RwLock::new(()),
            superseded: Mutex::new(Superseded::default()),
            write_failed: AtomicBool::new(false),
            entries,
            pages: table,
            circular_buffer,
            classes,
            leaf_fanout,
        }
    }

    /// A map over `store` with a circular buffer and ladder from a validated
    /// `config`.
    pub(super) fn for_config(
        store: Box<dyn PageStore>,
        pages: impl IntoIterator<Item = Option<PageNumber>>,
        config: &TreeConfig,
    ) -> Result<Self, TreeError> {
        let classes = config.size_classes()?;
        let circular_buffer = CircularBuffer::new(
            config.circular_buffer_bytes,
            &config.buffer_classes(&classes),
            u32::from(config.second_chance_percent),
        )
        .map_err(|_| TreeError::InvalidConfig("invalid circular-buffer budget"))?;
        Ok(Self::new(store, pages, circular_buffer, classes))
    }

    /// Number of leaf IDs, live or holes; IDs are `0..len()`.
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn store(&self) -> &dyn PageStore {
        self.store.as_ref()
    }

    /// Give up the map and return its store. Buffered mini-pages are lost;
    /// checkpoint first to keep them.
    pub(super) fn into_store(mut self) -> Box<dyn PageStore> {
        self.release_blocks();
        let placeholder: Box<dyn PageStore> = Box::new(ReleasedStore);
        std::mem::replace(&mut self.store, placeholder)
    }

    /// Return every mini-page block to the circular buffer, discarding the
    /// buffered records. Without this, dropping the map with blocks out would
    /// make the circular buffer leak its slab.
    pub(super) fn release_blocks(&mut self) {
        for entry in self.entries.iter() {
            let mut entry = entry.write();
            if let Some(block) = entry.cached.take() {
                self.circular_buffer.free(block);
            }
        }
    }

    /// Buffer one record in `leaf`'s mini-page, allocating, compacting, or
    /// growing its block in a single allocation as needed. Never reads the
    /// base page.
    ///
    /// Returns `Ok(None)` if the circular buffer had no room; nothing changed
    /// then, and the caller must release its locks and make room.
    pub(super) fn buffer(
        &self,
        leaf: &mut LeafWrite<'_>,
        key: &[u8],
        state: RecordState<'_>,
    ) -> Result<Option<WriteOutcome>, TreeError> {
        if key.is_empty() {
            return Err(LeafError::EmptyKey.into());
        }
        let record = MiniPage::record_bytes(key, state);
        let first_class = self
            .classes
            .smallest_for(record)
            .ok_or(LeafError::RecordTooLarge)?;

        let CachedBlock::Mini(block) = &mut leaf.entry.cached else {
            debug_assert!(matches!(leaf.entry.cached, CachedBlock::None));
            let Some(mut block) = self.circular_buffer.alloc(first_class, Kind::Mini, leaf.id)
            else {
                return Ok(None);
            };
            MiniPageMut::init(block.as_mut())
                .apply(key, state)
                .expect("first_class fits the incoming record");
            leaf.entry.bump();
            leaf.entry.cached = CachedBlock::Mini(block);
            return Ok(Some(WriteOutcome::Buffered));
        };

        let mut mini = MiniPageMut::from_bytes(block.as_mut());
        let to_outcome = |applied| match applied {
            Apply::Applied => WriteOutcome::Buffered,
            Apply::SkippedDirty => WriteOutcome::SkippedDirty,
        };
        match mini.apply(key, state) {
            Ok(applied) => {
                leaf.entry.bump();
                return Ok(Some(to_outcome(applied)));
            }
            Err(LeafError::NodeFull) if mini.compact() > 0 => {
                if let Ok(applied) = mini.apply(key, state) {
                    leaf.entry.bump();
                    return Ok(Some(to_outcome(applied)));
                }
            }
            Err(LeafError::NodeFull | LeafError::RecordTooLarge) => {}
            Err(error) => return Err(error.into()),
        }

        // `LeafNode::upsert_if` rejects `RecordTooLarge` before running its predicate,
        // so check clean-over-dirty here to avoid growing just to return `SkippedDirty`.
        if !state.kind().is_dirty()
            && mini
                .page()
                .get(key)
                .is_some_and(|existing| existing.state.kind().is_dirty())
        {
            return Ok(Some(WriteOutcome::SkippedDirty));
        }

        let Some(next) = self.classes.next(mini.page().capacity()) else {
            return Ok(Some(WriteOutcome::NeedsMerge));
        };
        // Exclude any existing entry for `key` from both the budget and `copy_if`:
        // replacing `key` with a larger value during growth otherwise leaves a dead
        // payload hole that could overflow a tightly-sized target class.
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

        // Always climb at least one class (`needed.max(next)`) to bound growth
        // relocations to `O(log M)`, and allocate before replacing the block so
        // a full buffer leaves the existing mini-page intact.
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
    }

    /// Copy `leaf`'s mini-page into a fresh same-size block at the tail of the
    /// circular buffer, dropping unreferenced clean records and clearing clock
    /// reference bits. Best effort: leaves the block unchanged if full.
    pub(super) fn relocate_mini(&self, leaf: &mut LeafWrite<'_>) {
        let CachedBlock::Mini(block) = &mut leaf.entry.cached else {
            return;
        };
        let Some(mut fresh) = self
            .circular_buffer
            .alloc(block.as_ref().len(), Kind::Mini, leaf.id)
        else {
            return;
        };
        MiniPage::from_atomic(block.as_atomic_bytes()).copy_if(fresh.as_mut(), |record, marked| {
            record.state.kind().is_dirty() || marked
        });
        let old = std::mem::replace(block, fresh);
        leaf.entry.bump();
        self.circular_buffer.free(old);
    }

    /// Write a dirty full page back to the store and mark it clean. Nothing
    /// to do for a clean full page or any other residency.
    pub(super) fn write_back(&self, leaf: &mut LeafWrite<'_>) -> Result<(), TreeError> {
        let id = leaf.id;
        let CachedBlock::Full { block, dirty } = &mut leaf.entry.cached else {
            return Ok(());
        };
        if !*dirty {
            return Ok(());
        }
        let n = block.as_ref().len();
        with_scratch(|scratch| {
            scratch.page[..n].copy_from_slice(block.as_ref());
            self.write_through(&mut [(id, &mut scratch.page[..n])])
        })?;
        *dirty = false;
        Ok(())
    }

    /// Release a full page: write it back if dirty, then free its block. The
    /// leaf becomes `Base`. On a write error the leaf stays `Full` and dirty.
    pub(super) fn release_full(&self, leaf: &mut LeafWrite<'_>) -> Result<(), TreeError> {
        self.write_back(leaf)?;
        if let Some((block, _)) = leaf.take_full() {
            self.circular_buffer.free(block);
        }
        Ok(())
    }

    /// Whether `leaf`'s entry still holds the block that `victim` names.
    pub(super) fn holds(&self, leaf: &LeafWrite<'_>, victim: &Victim) -> bool {
        leaf.entry
            .cached
            .block()
            .is_some_and(|block| block.is(victim))
    }

    /// Lock leaf `id` exclusively without waiting; `None` if it is busy or
    /// not a live leaf.
    pub(super) fn try_write(&self, id: LeafId) -> Option<LeafWrite<'_>> {
        let entry = self.entry(id).ok()?.try_write()?;
        (!entry.freed).then_some(LeafWrite { id, entry })
    }

    /// Lock leaf `id` exclusively if it is a live leaf.
    pub(super) fn write_if_live(&self, id: LeafId) -> Option<LeafWrite<'_>> {
        self.write(id).ok()
    }

    /// Number of leaves holding a mini-page. Takes each shared lock in turn.
    pub(super) fn buffered(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.read().cached, CachedBlock::Mini(_)))
            .count()
    }

    fn entry(&self, id: LeafId) -> Result<&RwLock<LeafEntry>, TreeError> {
        self.entries
            .get(id.index())
            .ok_or(TreeError::UnknownLeaf(id))
    }

    /// Whether `id` names a live leaf. Takes the entry's shared lock briefly.
    #[cfg(test)]
    pub(super) fn is_live(&self, id: LeafId) -> bool {
        self.entry(id).is_ok_and(|entry| !entry.read().freed)
    }

    /// Lock leaf `id` shared. `UnknownLeaf` if it is not a live leaf.
    pub(super) fn read(&self, id: LeafId) -> Result<LeafRead<'_>, TreeError> {
        let entry = self.entry(id)?.read();
        if entry.freed {
            return Err(TreeError::UnknownLeaf(id));
        }
        Ok(LeafRead { id, entry })
    }

    /// Lock leaf `id` exclusively. `UnknownLeaf` if it is not a live leaf.
    pub(super) fn write(&self, id: LeafId) -> Result<LeafWrite<'_>, TreeError> {
        let entry = self.entry(id)?.write();
        if entry.freed {
            return Err(TreeError::UnknownLeaf(id));
        }
        Ok(LeafWrite { id, entry })
    }

    /// Allocate a fresh leaf ID with no stored page and return it locked
    /// exclusively. It is unreachable until a separator names it. Its first
    /// write-through allocates its page.
    pub(super) fn alloc(&self) -> Result<LeafWrite<'_>, TreeError> {
        let index = self
            .next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |index| {
                (index < MAX_LEAVES).then_some(index + 1)
            })
            .map_err(|_| TreeError::TooManyLeaves)?;
        self.entries.grow_to(index + 1);
        self.pages.grow_to(index + 1);
        let id = LeafId::from_index(index);
        let mut entry = self.entry(id)?.write();
        *entry = LeafEntry::default();
        self.pages
            .get(index)
            .expect("a known leaf")
            .store(NO_PAGE, Ordering::Release);
        Ok(LeafWrite { id, entry })
    }

    /// Give up a fresh, never-reachable leaf, for a split that failed after
    /// `alloc`. A written page is zeroed and freed, so a later `open` does
    /// not read it as a leaf.
    pub(super) fn discard(&self, mut leaf: LeafWrite<'_>) -> Result<(), TreeError> {
        if let Some(page_number) = self.page_of(leaf.id) {
            // Free the page only once zeroed: if a step fails, the entry
            // stays live and keeps its page.
            let n = self.store.page_size();
            with_scratch(|scratch| {
                scratch.page[..n].fill(0);
                self.store.write(page_number, &scratch.page[..n])
            })?;
            self.store.free(page_number)?;
            self.pages
                .get(leaf.id.index())
                .expect("a known leaf")
                .store(NO_PAGE, Ordering::Release);
        }
        leaf.entry.freed = true;
        Ok(())
    }

    /// The page number of leaf `id`'s stored page, if it has one.
    pub(super) fn page_of(&self, id: LeafId) -> Option<PageNumber> {
        let raw = self.pages.get(id.index())?.load(Ordering::Acquire);
        PageNumber::new(raw)
    }

    /// Read leaf's base page into `buf` and check its header. This is the
    /// only function that reads a base page; the guard proves the caller
    /// holds the leaf's lock.
    ///
    /// `open` validated every page fully. Pages written since were produced
    /// by this process, so loads check only the O(1) header, and debug builds
    /// validate fully so that tests exercise it.
    pub(super) fn load_base<'s>(
        &self,
        leaf: &impl Locked,
        buf: &'s mut [u8],
    ) -> Result<&'s mut LeafNode, TreeError> {
        let id = leaf.id();
        let page_number = self.page_of(id).ok_or(TreeError::CorruptLeaf {
            id,
            reason: "no stored page",
        })?;
        self.store.read(page_number, buf)?;
        self.check_page(id, buf)
    }

    /// Check the bytes of leaf `id`'s stored page: the checksum, the header
    /// (in debug builds the whole page), and the leaf it names.
    pub(super) fn check_page<'s>(
        &self,
        id: LeafId,
        buf: &'s mut [u8],
    ) -> Result<&'s mut LeafNode, TreeError> {
        if !bf_tree_leaf_node::verify_stored_checksum(buf) {
            return Err(TreeError::CorruptLeaf {
                id,
                reason: "checksum mismatch",
            });
        }
        let corrupt = |error| match error {
            LeafError::Corrupt(reason) => TreeError::CorruptLeaf { id, reason },
            other => TreeError::Leaf(other),
        };
        if cfg!(debug_assertions) {
            LeafNode::validate_bytes(buf).map_err(corrupt)?;
        }
        let page = LeafNode::check_header(buf, buf.len()).map_err(corrupt)?;
        if page.leaf() != Some(id) {
            return Err(TreeError::CorruptLeaf {
                id,
                reason: "names another leaf",
            });
        }

        Ok(page)
    }

    /// Acquire the write-through gate shared. Held around single-leaf
    /// write-throughs and across both `write_through_locked` and
    /// `Inner::install` during leaf splits (`SplitBegin` / `SplitInstall` in
    /// `spec/Checkpoint.tla`).
    pub(super) fn read_gate(&self) -> RwLockReadGuard<'_, ()> {
        self.gate.read()
    }

    /// Write base pages to the store, each to a fresh page number: stamp
    /// each with one new write sequence and its leaf, seal its checksum,
    /// write it, and record its page number. A page that a write
    /// replaces is kept until a commit covers the replacing sequence, so a
    /// committed page is never overwritten. This is the only page write in
    /// the tree. Returns the write sequence.
    ///
    /// The caller must hold the exclusive lock of every leaf in `pages` and
    /// pass the reachable leaf first; the others are written before it. A
    /// split passes both halves, so they share one sequence and a crash
    /// commits both or neither. Holds the write-through gate shared
    /// throughout, and takes no tree-level lock.
    pub(super) fn write_through(
        &self,
        pages: &mut [(LeafId, &mut [u8])],
    ) -> Result<u64, TreeError> {
        let gate = self.read_gate();
        self.write_through_locked(&gate, pages)
    }

    /// [`LeafFrames::write_through`] when the caller already holds `gate` shared
    /// (for example, `Tree::split_leaf`, which keeps the gate until the split
    /// separator is installed in `Inner`).
    pub(super) fn write_through_locked(
        &self,
        _gate: &RwLockReadGuard<'_, ()>,
        pages: &mut [(LeafId, &mut [u8])],
    ) -> Result<u64, TreeError> {
        let seq = self.write_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let (first, rest) = pages.split_first_mut().expect("at least one page");
        let mut allocated = Vec::with_capacity(1 + rest.len());
        for (id, bytes) in rest.iter_mut().chain([first]) {
            debug_assert!(
                self.entry(*id)?.try_read().is_none(),
                "the caller holds the leaf's exclusive lock"
            );
            if bytes.len() < 32 {
                return Err(TreeError::Leaf(LeafError::Corrupt("buffer is not a page")));
            }
            let page = LeafNode::from_bytes_mut(bytes);
            page.seal(*id, seq)?;
            let page_number = self.store.alloc()?;
            allocated.push((*id, page_number, bytes as &[u8]));
        }
        let batch: Vec<(PageNumber, &[u8])> = allocated
            .iter()
            .map(|&(_, page_number, bytes)| (page_number, bytes))
            .collect();
        if let Err(error) = self.store.write_batch(&batch) {
            // The bytes may have landed anyway, under a sequence that a later
            // commit would cover; so no later commit may happen.
            self.write_failed.store(true, Ordering::Release);
            return Err(error.into());
        }
        let mut superseded = self.superseded.lock();
        for (id, page_number, _) in allocated {
            let old = self
                .pages
                .get(id.index())
                .expect("a known leaf")
                .swap(page_number.raw(), Ordering::AcqRel);
            if let Some(old) = PageNumber::new(old) {
                superseded.pages.push((old, seq));
            }
            // Two leaves of one chunk can record out of sequence order.
            let chunk = id.index() / self.leaf_fanout;
            let latest = superseded.dirty_chunks.entry(chunk).or_default();
            *latest = seq.max(*latest);
        }
        Ok(seq)
    }

    /// Total number of leaf slots in `self.pages` (live leaves plus holes).
    pub(super) fn page_len(&self) -> usize {
        self.pages.len()
    }

    /// Snapshot only the `LeafId -> Option<PageNumber>` slots belonging to
    /// `chunks`, without taking any leaf lock (`O(dirty)` under `gate.write()`).
    pub(super) fn snapshot_chunks(
        &self,
        chunks: &[usize],
        total: usize,
    ) -> HashMap<usize, Vec<Option<PageNumber>>> {
        let fanout = self.leaf_fanout;
        let mut out = HashMap::with_capacity(chunks.len());
        for &chunk_idx in chunks {
            let start = chunk_idx * fanout;
            let end = (start + fanout).min(total);
            let slots: Vec<Option<PageNumber>> = (start..end)
                .map(|index| {
                    let raw = self
                        .pages
                        .get(index)
                        .expect("index below len")
                        .load(Ordering::Acquire);
                    PageNumber::new(raw)
                })
                .collect();
            out.insert(chunk_idx, slots);
        }
        out
    }

    /// Sorted level-0 `LeafTable` chunks changed since the last commit. The
    /// caller must hold `gate.write()`, so no write-through is in flight and
    /// every entry is at or below the write watermark.
    pub(super) fn dirty_chunks(&self) -> Vec<usize> {
        let superseded = self.superseded.lock();
        superseded.dirty_chunks.keys().copied().collect()
    }

    /// Forget the dirty chunks that a commit at watermark `written` covers. A
    /// chunk written again since the cut stays dirty.
    pub(super) fn clear_dirty_chunks_through(&self, written: u64) {
        let mut superseded = self.superseded.lock();
        superseded.dirty_chunks.retain(|_, seq| *seq > written);
    }

    /// Queue additional superseded pages (replaced inner or table pages) under
    /// `seq` so they follow the same `FreePin` snapshot pinning as leaf pages.
    pub(super) fn record_superseded(&self, pages: impl IntoIterator<Item = PageNumber>, seq: u64) {
        let mut superseded = self.superseded.lock();
        for page in pages {
            superseded.pages.push((page, seq));
        }
    }

    /// Whether a page write failed since the map was created.
    pub(super) fn write_failed(&self) -> bool {
        self.write_failed.load(Ordering::Acquire)
    }

    /// Take every superseded page recorded so far.
    #[cfg(test)]
    pub(super) fn take_superseded(&self) -> Vec<(PageNumber, u64)> {
        std::mem::take(&mut self.superseded.lock().pages)
    }

    /// Take the superseded pages whose replacing write is at or below
    /// `written`; later ones stay until a commit covers them.
    pub(super) fn take_superseded_through(&self, written: u64) -> Vec<PageNumber> {
        let mut superseded = self.superseded.lock();
        if superseded.pins > 0 {
            // A snapshot is copying committed pages; a later commit frees.
            return Vec::new();
        }
        let (covered, later): (Vec<_>, Vec<_>) = superseded
            .pages
            .drain(..)
            .partition(|&(_, seq)| seq <= written);
        superseded.pages = later;
        covered
            .into_iter()
            .map(|(page_number, _)| page_number)
            .collect()
    }

    /// Keep every superseded page until the returned pin drops.
    pub(super) fn pin_frees(&self) -> FreePin<'_> {
        self.superseded.lock().pins += 1;
        FreePin { leaves: self }
    }

    /// The write watermark: the last sequence drawn, read with the gate
    /// held exclusively, so every write-through at or below it has finished
    /// its writes and recorded its superseded pages.
    #[cfg(test)]
    pub(super) fn write_watermark(&self) -> u64 {
        self.write_watermark_with(|| ()).0
    }

    /// [`LeafFrames::write_watermark`], and `also` read under the same
    /// exclusive gate.
    pub(super) fn write_watermark_with<R>(&self, also: impl FnOnce() -> R) -> (u64, R) {
        let _none_in_flight = self.gate.write();
        (self.write_seq.load(Ordering::Acquire), also())
    }

    /// Free pages that a durable write replaced. Called with no lock held.
    pub(super) fn free_pages(
        &self,
        pages: impl IntoIterator<Item = PageNumber>,
    ) -> Result<(), TreeError> {
        for page_number in pages {
            self.store.free(page_number)?;
        }
        Ok(())
    }

    /// Continue write sequences above `seq`, after open.
    pub(super) fn start_write_seq(&self, seq: u64) {
        self.write_seq.store(seq, Ordering::Release);
    }

    /// Hold the write-through gate shared, as a write-through in flight does.
    #[cfg(test)]
    pub(super) fn hold_gate(&self) -> bf_tree_sync::RwLockReadGuard<'_, ()> {
        self.gate.read()
    }

    /// The last write sequence drawn.
    #[cfg(test)]
    pub(super) fn write_seq(&self) -> u64 {
        self.write_seq.load(Ordering::Acquire)
    }

    /// Make every completed write durable.
    pub(super) fn sync(&self) -> Result<(), TreeError> {
        self.store.sync()?;
        Ok(())
    }
}

#[cfg(test)]
impl LeafFrames {
    /// Apply `records` to leaf `id`'s mini-page, as they are, without growing
    /// it or merging. A leaf without a mini-page gets one, allocated from the
    /// circular buffer at the smallest class that holds the records. Test
    /// fixtures build buffered leaves, including clean records, this way.
    /// `NodeFull` if an existing mini-page cannot take the records; records
    /// applied before the failure stay.
    pub(super) fn install_mini(
        &self,
        id: LeafId,
        records: &[(&[u8], bf_tree_leaf_node::RecordState<'_>)],
    ) -> Result<(), TreeError> {
        let mut leaf = self.write(id)?;
        let mut block = match leaf.take_mini() {
            Some(block) => block,
            None => {
                let bytes: usize = records
                    .iter()
                    .map(|(key, state)| 8 + key.len() + state.value().map_or(0, <[u8]>::len))
                    .sum();
                let class = self
                    .classes
                    .smallest_for(bytes)
                    .ok_or(TreeError::Leaf(LeafError::RecordTooLarge))?;
                let mut block = self
                    .circular_buffer
                    .alloc(class, Kind::Mini, id)
                    .ok_or(TreeError::InvalidConfig("circular buffer full"))?;
                MiniPageMut::init(block.as_mut());
                block
            }
        };
        let mut mini = MiniPageMut::from_bytes(block.as_mut());
        let applied = records
            .iter()
            .try_for_each(|(key, state)| mini.apply(key, *state).map(drop));
        leaf.put_mini(Some(block));
        Ok(applied?)
    }

    /// A copy of leaf `id`'s mini-page bytes, if it has one.
    pub(super) fn mini_copy(&self, id: LeafId) -> Option<Vec<u8>> {
        let leaf = self.read(id).ok()?;
        match leaf.residency() {
            Residency::Mini(mini) => Some(Self::copy_page_bytes(mini.page())),
            Residency::Full(_) | Residency::Base => None,
        }
    }

    /// A copy of leaf `id`'s base page, read under its shared lock: its full
    /// page if it has one.
    pub(super) fn page_copy(&self, id: LeafId) -> Result<Vec<u8>, TreeError> {
        let leaf = self.read(id)?;
        // A full page is the leaf's current base page, possibly newer than
        // the store.
        if let Residency::Full(page) = leaf.residency() {
            return Ok(Self::copy_page_bytes(page));
        }
        let n = self.store.page_size();
        with_scratch(|scratch| {
            self.load_base(&leaf, &mut scratch.page[..n])?;
            Ok(scratch.page[..n].to_vec())
        })
    }

    fn copy_page_bytes(page: &LeafNode) -> Vec<u8> {
        page.as_atomic()
            .iter()
            .map(|byte| byte.load(std::sync::atomic::Ordering::Relaxed))
            .collect()
    }

    /// Overwrite leaf `id`'s base page under its exclusive lock, without
    /// checking the bytes. Test fixtures build pages this way.
    pub(super) fn overwrite(&self, id: LeafId, bytes: &mut [u8]) -> Result<(), TreeError> {
        let leaf = self.write(id)?;
        self.write_through(&mut [(leaf.id(), bytes)]).map(drop)
    }

    /// Each leaf's page number, or `None` for a hole: what `LeafFrames::new`
    /// takes to map the same store afresh.
    pub(super) fn page_numbers(&self) -> Vec<Option<PageNumber>> {
        (0..self.len())
            .map(|index| {
                let id = LeafId::from_index(index);
                self.is_live(id).then(|| self.page_of(id)).flatten()
            })
            .collect()
    }

    /// Make the next allocated leaf ID `next`, to test the 32-bit limit
    /// without allocating billions of leaves.
    pub(super) fn set_next_leaf(&self, next: usize) {
        self.next.store(next, Ordering::Relaxed);
    }

    /// Allocate a leaf ID and return it, unlocked and unreachable.
    pub(super) fn alloc_id(&self) -> Result<LeafId, TreeError> {
        Ok(self.alloc()?.id())
    }
}

impl Drop for LeafFrames {
    fn drop(&mut self) {
        self.release_blocks();
    }
}

/// The store a map holds after `into_store` moved its real store out; the
/// map is dropped right after, so no method is ever called.
#[derive(Debug)]
struct ReleasedStore;

impl PageStore for ReleasedStore {
    fn page_size(&self) -> usize {
        unreachable!("released store")
    }
    fn page_count(&self) -> u64 {
        unreachable!("released store")
    }
    fn alloc(&self) -> Result<PageNumber, bf_tree_store::StoreError> {
        unreachable!("released store")
    }
    fn free(&self, _: PageNumber) -> Result<(), bf_tree_store::StoreError> {
        unreachable!("released store")
    }
    fn read(&self, _: PageNumber, _: &mut [u8]) -> Result<(), bf_tree_store::StoreError> {
        unreachable!("released store")
    }
    fn write(&self, _: PageNumber, _: &[u8]) -> Result<(), bf_tree_store::StoreError> {
        unreachable!("released store")
    }
    fn sync(&self) -> Result<(), bf_tree_store::StoreError> {
        unreachable!("released store")
    }
    fn superblock(&self) -> &bf_tree_store::Superblock {
        unreachable!("released store")
    }
    fn state(&self) -> bf_tree_store::State {
        unreachable!("released store")
    }
    fn commit(&self, _: &bf_tree_store::State) -> Result<(), bf_tree_store::StoreError> {
        unreachable!("released store")
    }
}

/// Superseded pages, dirty `LeafTable` chunks, and the snapshots that pin them.
#[derive(Debug, Default)]
struct Superseded {
    pages: Vec<(PageNumber, u64)>,
    /// The latest write sequence of each `LeafTable` chunk changed since the
    /// last commit.
    dirty_chunks: BTreeMap<usize, u64>,
    pins: usize,
}

/// While held, no superseded page is freed (see [`LeafFrames::pin_frees`]).
pub(super) struct FreePin<'m> {
    leaves: &'m LeafFrames,
}

impl Drop for FreePin<'_> {
    fn drop(&mut self) {
        self.leaves.superseded.lock().pins -= 1;
    }
}

/// Leaf IDs below this fit a stored page's 32-bit leaf stamp.
const MAX_LEAVES: usize = u32::MAX as usize;

/// The largest legal page; scratch buffers are sliced to the tree's size.
pub(super) const MAX_PAGE: usize = 4096;

/// 4096-byte-aligned scratch buffer so `O_DIRECT` reads and writes bypass
/// bounce copies without `unsafe`.
#[repr(C, align(4096))]
pub(super) struct AlignedScratch([u8; MAX_PAGE]);

impl std::ops::Deref for AlignedScratch {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl std::ops::DerefMut for AlignedScratch {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

/// One thread's buffers for loading base pages.
pub(super) struct Scratch {
    pub(super) page: Box<AlignedScratch>,
    /// The right half of a split.
    pub(super) right: Box<AlignedScratch>,
}

impl Scratch {
    fn new() -> Self {
        Self {
            page: Box::new(AlignedScratch([0; MAX_PAGE])),
            right: Box::new(AlignedScratch([0; MAX_PAGE])),
        }
    }
}

thread_local! {
    static SCRATCH: RefCell<Option<Scratch>> = const { RefCell::new(None) };
}

/// Lend this thread's scratch to `f`. Tree code does not nest calls; a
/// nested call from a user callback gets a temporary scratch instead of a
/// panic, and the outer scratch goes back to the thread afterwards.
pub(super) fn with_scratch<R>(f: impl FnOnce(&mut Scratch) -> R) -> R {
    let mut scratch = SCRATCH
        .with(|cell| cell.borrow_mut().take())
        .unwrap_or_else(Scratch::new);
    let result = f(&mut scratch);
    SCRATCH.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(scratch);
        }
    });
    result
}
