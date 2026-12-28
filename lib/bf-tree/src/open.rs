//! Reopening a tree from its persisted `LeafTable`, `InnerTable`, and
//! `InnerNode` pages.
//!
//! `Tree::open` reads only the superblock, the shadow-paged ID tables, and the
//! persisted inner nodes — zero leaf pages are read on startup. Unreferenced
//! pages (such as orphaned writes from a crash before `store.commit()`) are
//! returned directly to the store's free list. Call [`Tree::verify_leaves`] to
//! scrub and validate every live leaf page on demand.

use std::collections::HashSet;
use std::sync::Arc;

use super::inner::Inner;
use super::inner_frames::Image;
use super::leaf_frames::{LeafFrames, with_scratch};
use super::{PersistedTables, Tree, TreeConfig, TreeError};
use bf_tree_inner_node::InnerNode;
use bf_tree_leaf_node::{LeafError, LeafNode};
use bf_tree_node_id::{ChildRef, InnerId, LeafId};
use bf_tree_node_table::NodeTable;
use bf_tree_store::{AlignedBuf, PageNumber, PageStore, StoreError, Superblock};
use bf_tree_sync::atomic::Ordering;

impl Tree {
    /// Open a tree from a store written by [`Tree::create`] and
    /// [`Tree::checkpoint`], or by [`Tree::write_snapshot`].
    ///
    /// Reads only the superblock, `LeafTable`, `InnerTable`, and persisted
    /// `InnerNode` pages (verifying CRC32C checksums, node IDs, and structural
    /// invariants). Leaf pages stay on disk and are verified on load or via
    /// [`Tree::verify_leaves`]. Every unreferenced physical page in
    /// `0..store.page_count()` is freed.
    ///
    /// Modeled by `CrashReopen` in `spec/Checkpoint.tla`.
    pub fn open(store: Box<dyn PageStore>) -> Result<Self, TreeError> {
        let config = TreeConfig::from(store.superblock());
        Self::open_with(config, store)
    }

    /// [`Tree::open`] with chosen runtime settings, such as the
    /// circular-buffer budget. The layout settings in `config` must match the
    /// store's superblock.
    pub fn open_with(config: TreeConfig, store: Box<dyn PageStore>) -> Result<Self, TreeError> {
        if Superblock::from(&config) != *store.superblock() {
            return Err(TreeError::InvalidStore(
                "store superblock differs from the configuration",
            ));
        }
        config.validate()?;

        let state = store.state();
        if state.leaf_table_root.is_none() {
            return Err(TreeError::InvalidStore("store has no committed leaf table"));
        }

        let loaded_leaves = NodeTable::load(store.as_ref(), state.leaf_table_root)?;
        let loaded_inners = NodeTable::load(store.as_ref(), state.inner_table_root)?;
        let page_count = store.page_count();

        let mut live_pages = HashSet::new();
        for &page in loaded_leaves
            .table_pages
            .iter()
            .chain(&loaded_inners.table_pages)
        {
            if !live_pages.insert(page) {
                return Err(TreeError::InvalidStore(
                    "leaf and inner tables share a page",
                ));
            }
        }
        for page in loaded_leaves.entries.iter().copied().flatten() {
            if page.raw() >= page_count {
                return Err(TreeError::InvalidStore(
                    "leaf table references a page past the store end",
                ));
            }
            if !live_pages.insert(page) {
                return Err(TreeError::InvalidStore(
                    "duplicate page reference in leaf table",
                ));
            }
        }
        for entry in &loaded_inners.entries {
            let Some(page) = *entry else {
                return Err(TreeError::InvalidStore("inner table contains a hole"));
            };
            if page.raw() >= page_count {
                return Err(TreeError::InvalidStore(
                    "inner table references a page past the store end",
                ));
            }
            if !live_pages.insert(page) {
                return Err(TreeError::InvalidStore(
                    "duplicate page reference in inner table",
                ));
            }
        }

        let root = Inner::unpack_root(state.root);
        match root {
            ChildRef::Leaf(id) => {
                if loaded_leaves
                    .entries
                    .get(id.index())
                    .copied()
                    .flatten()
                    .is_none()
                {
                    return Err(TreeError::InvalidStore(
                        "root leaf does not exist in leaf table",
                    ));
                }
                if !loaded_inners.entries.is_empty() {
                    return Err(TreeError::InvalidStore(
                        "leaf root store contains inner nodes",
                    ));
                }
            }
            ChildRef::Inner(id) => {
                if id.index() >= loaded_inners.entries.len() {
                    return Err(TreeError::InvalidStore(
                        "root inner node does not exist in inner table",
                    ));
                }
            }
        }

        let inner = Inner::new(config.inner_capacity, root);
        let inner_count = loaded_inners.entries.len();
        let mut buf = AlignedBuf::zeroed(store.page_size());
        for (index, entry) in loaded_inners.entries.iter().enumerate() {
            let page_num = entry.expect("checked non-hole above");
            store.read(page_num, &mut buf)?;
            let node_bytes = &buf.as_slice()[..config.inner_capacity];
            let expected_id = InnerId::from_index(index);
            let node = check_inner(expected_id, page_num, node_bytes)?;
            for child_idx in 0..node.child_count() {
                let child = node.child_at(child_idx).expect("child index in range");
                let valid = match child {
                    ChildRef::Leaf(id) => loaded_leaves
                        .entries
                        .get(id.index())
                        .copied()
                        .flatten()
                        .is_some(),
                    ChildRef::Inner(id) => id.index() < inner_count,
                };
                if !valid {
                    return Err(TreeError::CorruptPage {
                        page_number: page_num,
                        reason: "inner node references missing child",
                    });
                }
            }

            let mut image = Image::new();
            Arc::get_mut(&mut image)
                .expect("fresh image is unshared")
                .bytes_mut()[..config.inner_capacity]
                .copy_from_slice(node_bytes);
            let loaded_id = inner.load_frame(image);
            debug_assert_eq!(loaded_id, expected_id);
        }

        // Reclaim every page not referenced by the committed cut.
        for raw in 0..page_count {
            let page = PageNumber::new(raw).expect("page_count < u64::MAX");
            if !live_pages.contains(&page) {
                match store.free(page) {
                    Ok(()) | Err(StoreError::FreedPage(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }

        let leaves = LeafFrames::for_config(store, loaded_leaves.entries, &config)?;
        leaves.start_write_seq(state.write_seq);
        let tables = PersistedTables {
            leaves: loaded_leaves.table,
            inners: loaded_inners.table,
            inner_pages: loaded_inners.entries,
        };
        let tree = Self::assemble(config, inner, leaves, tables);
        tree.applied.store(state.applied_seq, Ordering::Release);
        tree.last_seq.store(state.applied_seq, Ordering::Release);
        Ok(tree)
    }

    /// Read and fully validate every live leaf page currently stored on disk
    /// (CRC32C checksum, leaf ID stamp, structural layout, and fences).
    pub fn verify_leaves(&self) -> Result<(), TreeError> {
        let n = self.config.leaf_capacity;
        for index in 0..self.leaves.len() {
            let id = LeafId::from_index(index);
            let leaf = match self.leaves.read(id) {
                Ok(leaf) => leaf,
                Err(TreeError::UnknownLeaf(_)) => continue,
                Err(error) => return Err(error),
            };
            with_scratch(|scratch| {
                self.leaves.load_base(&leaf, &mut scratch.page[..n])?;
                let corrupt = |error| match error {
                    LeafError::Corrupt(reason) => TreeError::CorruptLeaf { id, reason },
                    other => TreeError::Leaf(other),
                };
                let page = LeafNode::validate_bytes(&mut scratch.page[..n]).map_err(corrupt)?;
                if page.fences().is_none() {
                    return Err(TreeError::CorruptLeaf {
                        id,
                        reason: "stored leaf has no fences",
                    });
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}

/// Check the bytes of inner node `id`'s stored page: the checksum, the
/// structure, and the node it names.
pub(super) fn check_inner(
    id: InnerId,
    page_number: PageNumber,
    bytes: &[u8],
) -> Result<&InnerNode, TreeError> {
    let corrupt = |reason| TreeError::CorruptPage {
        page_number,
        reason,
    };
    if !InnerNode::verify_checksum(bytes) {
        return Err(corrupt("inner node checksum mismatch"));
    }
    let node = InnerNode::validate(bytes)
        .map_err(|_| corrupt("inner node failed structural validation"))?;
    if node.inner_id() != Some(id) {
        return Err(corrupt("inner node ID stamp mismatch"));
    }
    Ok(node)
}
