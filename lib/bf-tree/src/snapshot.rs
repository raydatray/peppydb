//! A consistent copy of the committed image, streamed while the tree runs.

use std::io::Write;

use super::open::check_inner;
use super::{Tree, TreeError};
use bf_tree_node_id::{InnerId, LeafId};
use bf_tree_node_table::{NodeTable, encode_fresh_table};
use bf_tree_store::{AlignedBuf, PageNumber, SUPERBLOCK_BYTES, State};

impl Tree {
    /// Write the committed image to `out` as a compact store file, and return
    /// its committed state (with the output file's re-indexed table roots).
    /// Writers and checkpoints keep running.
    ///
    /// Acquires a [`FreePin`] before reading `store.state()`, so no leaf,
    /// inner, or table page referenced by the committed cut can be freed or
    /// reused during the stream. Reads only the committed `LeafTable`,
    /// `InnerTable`, live leaf pages, and live inner pages — never scanning
    /// free or uncommitted pages.
    ///
    /// Every copied page is checked first. A replica verifies a leaf only when
    /// it reads it, so an unchecked copy could spread local damage to every
    /// replica built from it.
    pub fn write_snapshot(&self, out: &mut dyn Write) -> Result<State, TreeError> {
        let _pin = self.leaves.pin_frees();
        let store = self.leaves.store();
        let state = store.state();
        let loaded_leaves = NodeTable::load(store, state.leaf_table_root)?;
        let loaded_inners = NodeTable::load(store, state.inner_table_root)?;

        let page_size = store.page_size();
        let mut next_out_page: u64 = 0;

        // Re-index live leaf pages contiguously starting at page 0.
        let mut src_leaves = Vec::new();
        let mut out_leaf_entries = Vec::with_capacity(loaded_leaves.entries.len());
        for (index, entry) in loaded_leaves.entries.into_iter().enumerate() {
            match entry {
                Some(src) => {
                    let dst = PageNumber::new(next_out_page)
                        .ok_or(TreeError::InvalidStore("snapshot page number overflow"))?;
                    next_out_page += 1;
                    src_leaves.push((LeafId::from_index(index), src));
                    out_leaf_entries.push(Some(dst));
                }
                None => out_leaf_entries.push(None),
            }
        }

        // Re-index live inner pages right after the leaf pages.
        let mut src_inners = Vec::with_capacity(loaded_inners.entries.len());
        let mut out_inner_entries = Vec::with_capacity(loaded_inners.entries.len());
        for (index, entry) in loaded_inners.entries.into_iter().enumerate() {
            let Some(src) = entry else {
                return Err(TreeError::InvalidStore("inner table contains a hole"));
            };
            let dst = PageNumber::new(next_out_page)
                .ok_or(TreeError::InvalidStore("snapshot page number overflow"))?;
            next_out_page += 1;
            src_inners.push((InnerId::from_index(index), src));
            out_inner_entries.push(Some(dst));
        }

        let (leaf_table_root, leaf_table_pages) =
            encode_fresh_table(page_size, &out_leaf_entries, next_out_page)?;
        next_out_page += leaf_table_pages.len() as u64;
        let (inner_table_root, inner_table_pages) =
            encode_fresh_table(page_size, &out_inner_entries, next_out_page)?;

        let out_state = State {
            inner_table_root,
            leaf_table_root,
            ..state
        };

        let output = |error: std::io::Error| TreeError::SnapshotOutput {
            kind: error.kind(),
            code: error.raw_os_error(),
        };
        let mut block = vec![0; SUPERBLOCK_BYTES];
        store.superblock().encode(&out_state, &mut block)?;
        out.write_all(&block).map_err(output)?; // copy 0
        out.write_all(&block).map_err(output)?; // copy 1

        let mut page = AlignedBuf::zeroed(page_size);
        for (id, src) in src_leaves {
            store.read(src, &mut page)?;
            self.leaves.check_page(id, &mut page)?;
            out.write_all(&page).map_err(output)?;
        }
        for (id, src) in src_inners {
            store.read(src, &mut page)?;
            check_inner(id, src, &page[..self.config.inner_capacity])?;
            out.write_all(&page).map_err(output)?;
        }
        for buf in leaf_table_pages.iter().chain(&inner_table_pages) {
            out.write_all(buf).map_err(output)?;
        }
        out.flush().map_err(output)?;
        Ok(out_state)
    }
}
