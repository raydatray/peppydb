//! Shadow-paged dense ID -> [`PageNumber`] radix mapping tables.
//!
//! Used by `bf-tree` to persist both `LeafId -> PageNumber` (`LeafTable`) and
//! `InnerId -> PageNumber` (`InnerTable`) inside a [`PageStore`] with `O(dirty)`
//! checkpoint I/O and RAM and zero background compaction.
//!
//! Fanout is computed dynamically from `store.page_size()`:
//!
//! ```text
//! fanout = (page_size - 24) / 8
//! ```
//!
//! Level 0 holds chunks of `fanout` raw `PageNumber` slots (`u64::MAX` = empty).
//! Levels `1..` hold directory pages pointing to the level below until a single
//! root page remains. Updating one ID shadow-writes only its chunk and ancestor
//! directory page(s).

use std::collections::HashSet;

use bf_tree_store::{AlignedBuf, PageNumber, PageStore, StoreError};

mod layout;

pub use layout::slots_per_page;
use layout::{DecodedTablePage, decode_table_page, encode_table_page};

/// Errors produced when loading or flushing a [`NodeTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NodeTableError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("corrupt node table: {0}")]
    Corrupt(&'static str),
}

/// Where the pages of one persisted ID -> [`PageNumber`] table are on disk.
///
/// It does not hold the table's entries. Levels count up from the bottom:
/// `levels[0]` has the page of each chunk, `levels[1]` of each directory above
/// them, and so on. The last level is the root alone. An empty table has no
/// levels.
#[derive(Debug)]
pub struct NodeTable {
    page_size: usize,
    fanout: usize,
    levels: Vec<Vec<PageNumber>>,
    total_entries: usize,
}

/// Table pages that are written but not committed.
///
/// Give it to [`NodeTable::apply`] once the store has committed `root`. If there
/// is no commit, drop it: the table still describes the last one.
#[derive(Debug)]
pub struct PendingFlush {
    pub root: Option<PageNumber>,
    total_entries: usize,
    /// The `(level, index, page)` of each written table page, sorted. The root,
    /// if it was written, is last.
    updates: Vec<(usize, usize, PageNumber)>,
}

impl PendingFlush {
    /// The table pages that the flush wrote. Without a commit, nothing uses them.
    pub fn written(&self) -> impl Iterator<Item = PageNumber> + '_ {
        self.updates.iter().map(|&(_, _, page)| page)
    }
}

/// Result of loading a persisted [`NodeTable`] from a store.
#[derive(Debug)]
pub struct LoadedTable {
    pub table: NodeTable,
    pub entries: Vec<Option<PageNumber>>,
    /// Every physical [`PageNumber`] occupied by the table's chunk and
    /// directory pages.
    pub table_pages: Vec<PageNumber>,
}

impl NodeTable {
    /// An empty table with no on-disk pages.
    pub fn empty(page_size: usize) -> Self {
        let fanout = slots_per_page(page_size);
        assert!(fanout >= 2, "table page must hold at least two slots");
        Self {
            page_size,
            fanout,
            levels: Vec::new(),
            total_entries: 0,
        }
    }

    /// Load a persisted table starting from `root`, verifying every page's
    /// magic, level, slot count, CRC32C checksum, and non-cyclic references.
    pub fn load(
        store: &dyn PageStore,
        root: Option<PageNumber>,
    ) -> Result<LoadedTable, NodeTableError> {
        let page_size = store.page_size();
        let fanout = slots_per_page(page_size);
        let Some(root_page) = root else {
            return Ok(LoadedTable {
                table: Self::empty(page_size),
                entries: Vec::new(),
                table_pages: Vec::new(),
            });
        };

        let mut seen = HashSet::new();
        let mut table_pages = Vec::new();
        let mut buf = AlignedBuf::zeroed(page_size);

        let root_decoded = read_table_page(store, root_page, &mut buf, fanout, &mut seen)?;
        table_pages.push(root_page);

        let total_entries = usize::try_from(root_decoded.total_entries)
            .map_err(|_| NodeTableError::Corrupt("table total_entries exceeds usize"))?;
        if total_entries == 0 {
            return Err(NodeTableError::Corrupt(
                "non-empty table root declares zero entries",
            ));
        }

        let expected_levels = level_counts(total_entries, fanout);
        let root_level = root_decoded.level as usize;
        if root_level + 1 != expected_levels.len() {
            return Err(NodeTableError::Corrupt(
                "table root level disagrees with total_entries",
            ));
        }

        let mut levels: Vec<Vec<PageNumber>> = vec![Vec::new(); expected_levels.len()];
        levels[root_level] = vec![root_page];

        if root_level == 0 {
            if root_decoded.slots.len() != total_entries {
                return Err(NodeTableError::Corrupt(
                    "single-chunk table slot_count disagrees with total_entries",
                ));
            }
            let entries = root_decoded
                .slots
                .into_iter()
                .map(PageNumber::new)
                .collect();
            return Ok(LoadedTable {
                table: Self {
                    page_size,
                    fanout,
                    levels,
                    total_entries,
                },
                entries,
                table_pages,
            });
        }

        // Walk top-down from root_level - 1 down to level 0.
        let mut current_children = decode_child_pages(&root_decoded.slots)?;
        for level in (0..root_level).rev() {
            if current_children.len() != expected_levels[level] {
                return Err(NodeTableError::Corrupt(
                    "table level page count disagrees with total_entries",
                ));
            }
            levels[level] = current_children.clone();

            if level == 0 {
                let mut entries = Vec::with_capacity(total_entries);
                for (index, &chunk_page) in current_children.iter().enumerate() {
                    let decoded = read_table_page(store, chunk_page, &mut buf, fanout, &mut seen)?;
                    if decoded.level != 0 || decoded.total_entries != 0 {
                        return Err(NodeTableError::Corrupt("table chunk header mismatch"));
                    }
                    let expected_slots = if index + 1 == current_children.len() {
                        total_entries - index * fanout
                    } else {
                        fanout
                    };
                    if decoded.slots.len() != expected_slots {
                        return Err(NodeTableError::Corrupt(
                            "table chunk slot_count disagrees with total_entries",
                        ));
                    }
                    table_pages.push(chunk_page);
                    entries.extend(decoded.slots.into_iter().map(PageNumber::new));
                }
                return Ok(LoadedTable {
                    table: Self {
                        page_size,
                        fanout,
                        levels,
                        total_entries,
                    },
                    entries,
                    table_pages,
                });
            }

            let mut next_children = Vec::with_capacity(expected_levels[level - 1]);
            for &dir_page in &current_children {
                let decoded = read_table_page(store, dir_page, &mut buf, fanout, &mut seen)?;
                if decoded.level as usize != level || decoded.total_entries != 0 {
                    return Err(NodeTableError::Corrupt("table directory header mismatch"));
                }
                table_pages.push(dir_page);
                next_children.extend(decode_child_pages(&decoded.slots)?);
            }
            current_children = next_children;
        }

        unreachable!("loop returns at level 0")
    }

    pub fn root(&self) -> Option<PageNumber> {
        self.levels.last().and_then(|top| top.first().copied())
    }

    pub fn fanout(&self) -> usize {
        self.fanout
    }

    /// Sorted, deduplicated level-0 chunk indices that [`NodeTable::flush`]
    /// will read for `(total_entries, dirty_chunks)`.
    ///
    /// Callers can use this under a short lock (such as `gate.write()`) to
    /// snapshot only the entries belonging to dirty or newly grown chunks,
    /// keeping both lock hold time and RAM allocation strictly `O(dirty)`.
    pub fn required_chunks(&self, total_entries: usize, dirty_chunks: &[usize]) -> Vec<usize> {
        debug_assert!(total_entries >= self.total_entries, "IDs are never removed");
        let mut chunks = dirty_chunks.to_vec();
        if total_entries != self.total_entries {
            // Growth fills up the last chunk before it adds new ones.
            let last = self.levels.first().map_or(0, |level| level.len() - 1);
            chunks.extend(last..total_entries.div_ceil(self.fanout));
        }
        chunks.sort_unstable();
        chunks.dedup();

        chunks
    }

    /// Shadow-write all dirty and newly grown chunks (and their ancestor
    /// directories) into `store` via `write_batch`. `total_entries` never
    /// decreases.
    ///
    /// `entry_at(id)` is invoked **only** for IDs inside chunks returned by
    /// [`NodeTable::required_chunks`]. If nothing changed, writes 0 pages and
    /// returns the existing root.
    pub fn flush(
        &self,
        store: &dyn PageStore,
        total_entries: usize,
        dirty_chunks: &[usize],
        entry_at: impl Fn(usize) -> Option<PageNumber>,
    ) -> Result<PendingFlush, NodeTableError> {
        let mut dirty = self.required_chunks(total_entries, dirty_chunks);
        if dirty.is_empty() {
            return Ok(PendingFlush {
                root: self.root(),
                total_entries,
                updates: Vec::new(),
            });
        }

        let counts = level_counts(total_entries, self.fanout);
        let mut updates = Vec::new();
        let mut pages: Vec<(PageNumber, AlignedBuf)> = Vec::new();
        for level in 0..counts.len() {
            let slot_count = match level {
                0 => total_entries,
                _ => counts[level - 1],
            };
            let is_root = level + 1 == counts.len();
            let root_total = if is_root { total_entries as u64 } else { 0 };

            for &index in &dirty {
                let start = index * self.fanout;
                let end = (start + self.fanout).min(slot_count);
                let slots = (start..end).map(|slot| match level {
                    0 => entry_at(slot),
                    _ => Some(self.page_after(&updates, level - 1, slot)),
                });
                let buf = encode_table_page(self.page_size, level as u32, root_total, slots);
                let page = store.alloc()?;
                updates.push((level, index, page));
                pages.push((page, buf));
            }

            // A directory changes exactly if a page below it does. That also
            // covers growth: each new page, and the old root, which is no longer
            // the root, is above a dirty chunk.
            dirty.iter_mut().for_each(|index| *index /= self.fanout);
            dirty.dedup();
        }

        let batch: Vec<(PageNumber, &[u8])> = pages
            .iter()
            .map(|(page, buf)| (*page, buf.as_slice()))
            .collect();
        store.write_batch(&batch)?;

        Ok(PendingFlush {
            root: updates.last().map(|&(_, _, page)| page),
            total_entries,
            updates,
        })
    }

    /// The committed table pages that `pending` replaces. After its commit,
    /// nothing uses them.
    pub fn replaced_by<'a>(
        &'a self,
        pending: &'a PendingFlush,
    ) -> impl Iterator<Item = PageNumber> + 'a {
        pending
            .updates
            .iter()
            .filter_map(|&(level, index, _)| self.levels.get(level)?.get(index).copied())
    }

    /// Record that `pending` was committed.
    pub fn apply(&mut self, pending: PendingFlush) {
        for (level, index, page) in pending.updates {
            if level == self.levels.len() {
                self.levels.push(Vec::new());
            }
            let pages = &mut self.levels[level];
            match pages.get_mut(index) {
                Some(old) => *old = page,
                // New pages come in order, so there are no gaps.
                None => pages.push(page),
            }
            debug_assert_eq!(pages[index], page);
        }
        self.total_entries = pending.total_entries;
    }

    /// Where a table page is once the sorted `updates` are applied.
    fn page_after(
        &self,
        updates: &[(usize, usize, PageNumber)],
        level: usize,
        index: usize,
    ) -> PageNumber {
        let updated = updates.binary_search_by_key(&(level, index), |&(l, i, _)| (l, i));
        updated.map_or_else(|_| self.levels[level][index], |at| updates[at].2)
    }
}

/// Encode a fresh, contiguous table image starting at `first_page_number` for
/// snapshot streaming. Returns `(root_page, encoded_pages)`.
pub fn encode_fresh_table(
    page_size: usize,
    entries: &[Option<PageNumber>],
    first_page_number: u64,
) -> Result<(Option<PageNumber>, Vec<AlignedBuf>), NodeTableError> {
    if entries.is_empty() {
        return Ok((None, Vec::new()));
    }
    let fanout = slots_per_page(page_size);
    let counts = level_counts(entries.len(), fanout);
    let height = counts.len();

    let mut next_page = first_page_number;
    let mut alloc_page = || -> Result<PageNumber, NodeTableError> {
        let page = PageNumber::new(next_page)
            .ok_or(NodeTableError::Corrupt("snapshot page number overflow"))?;
        next_page += 1;
        Ok(page)
    };

    let mut pages = Vec::new();
    let mut prev_level = Vec::with_capacity(counts[0]);
    for chunk_idx in 0..counts[0] {
        let start = chunk_idx * fanout;
        let end = (start + fanout).min(entries.len());
        let slots = entries[start..end].iter().copied();
        let root_total = if height == 1 { entries.len() as u64 } else { 0 };
        pages.push(encode_table_page(page_size, 0, root_total, slots));
        prev_level.push(alloc_page()?);
    }

    for (level, &dir_count) in counts.iter().enumerate().skip(1) {
        let is_root = level + 1 == height;
        let mut cur_level = Vec::with_capacity(dir_count);
        for dir_idx in 0..dir_count {
            let start = dir_idx * fanout;
            let end = (start + fanout).min(prev_level.len());
            let slots = prev_level[start..end].iter().copied().map(Some);
            let root_total = if is_root { entries.len() as u64 } else { 0 };
            pages.push(encode_table_page(
                page_size,
                level as u32,
                root_total,
                slots,
            ));
            cur_level.push(alloc_page()?);
        }
        prev_level = cur_level;
    }

    Ok((prev_level.first().copied(), pages))
}

fn read_table_page(
    store: &dyn PageStore,
    page: PageNumber,
    buf: &mut AlignedBuf,
    fanout: usize,
    seen: &mut HashSet<PageNumber>,
) -> Result<DecodedTablePage, NodeTableError> {
    if !seen.insert(page) {
        return Err(NodeTableError::Corrupt(
            "table contains a duplicate or cyclic page reference",
        ));
    }
    store.read(page, buf)?;

    decode_table_page(buf.as_slice(), fanout)
}

fn decode_child_pages(slots: &[u64]) -> Result<Vec<PageNumber>, NodeTableError> {
    slots
        .iter()
        .map(|&raw| {
            PageNumber::new(raw).ok_or(NodeTableError::Corrupt(
                "table directory contains an empty child slot",
            ))
        })
        .collect()
}

/// Number of table pages at each level, from the chunks up to the one root.
fn level_counts(total_entries: usize, fanout: usize) -> Vec<usize> {
    let chunks = (total_entries > 0).then(|| total_entries.div_ceil(fanout));
    let above = |&count: &usize| (count > 1).then(|| count.div_ceil(fanout));
    std::iter::successors(chunks, above).collect()
}

#[cfg(test)]
mod tests;
