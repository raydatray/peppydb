use super::*;
use crate::inner::Path;
use bf_tree_node_id::InnerId;

mod apply;
mod bench;
mod bench_io;
mod buffered;
mod checkpoint;
mod concurrent;
mod config;
mod contention;
mod crash;
mod damage;
mod disk;
mod evict;
mod full;
mod inner_frames;
mod logged;
mod model;
mod open;
mod overlay;
mod promote;
mod read;
mod record;
mod route;
mod scan;
mod second_chance;
mod shadow;
mod snapshot;
mod store;
mod torn;
mod write;

/// Test trees get a 1 MiB circular buffer: valid for every test page size.
const TEST_BUFFER_BYTES: usize = 1 << 20;

fn config(
    leaf_capacity: usize,
    inner_capacity: usize,
    max_key_len: usize,
    max_value_len: usize,
) -> TreeConfig {
    TreeConfig {
        leaf_capacity,
        inner_capacity,
        max_key_len,
        max_value_len,
        circular_buffer_bytes: TEST_BUFFER_BYTES,
        second_chance_percent: DEFAULT_SECOND_CHANCE_PERCENT,
        // Off by default in tests, which assert residency and store writes;
        // tests of full pages and the policy models turn it on.
        write_load_full_page: false,
        // Off in tests unless they test caching, for the same reason.
        read_promotion_percent: 0,
        scan_promotion_percent: 0,
        read_record_cache: true,
        policy_seed: 0x5eed,
        on_store_failure: StoreFailurePolicy::RejectWrites,
    }
}

/// The value hand-built fixtures store for `key`.
fn value_of(key: &[u8]) -> Vec<u8> {
    key.iter().rev().copied().chain(*b"!").collect()
}

/// A tree with no nodes; fixtures allocate nodes and set the root.
fn empty_tree() -> Tree {
    let config = config(256, 128, 8, 16);
    let store = MemStore::new(Superblock::from(&config)).unwrap();
    Tree::assemble(
        config,
        Inner::new(
            config.inner_capacity,
            ChildRef::Leaf(LeafId::new(0).unwrap()),
        ),
        LeafFrames::for_config(Box::new(store), [], &config).unwrap(),
        PersistedTables::empty(config.leaf_capacity),
    )
}

/// Test aids over the routing layer.
impl Tree {
    /// Route `key` to its leaf and record the path, ignoring concurrency.
    fn locate(&self, key: &[u8]) -> (LeafId, Path) {
        self.inner.locate(key)
    }

    fn root(&self) -> ChildRef {
        self.inner.root()
    }

    fn set_root(&mut self, root: ChildRef) {
        self.inner.set_root(root);
    }
}

/// Collect a scan's records as owned key/value pairs; any error panics.
fn collect(scan: Scan<'_>) -> Vec<(Vec<u8>, Vec<u8>)> {
    scan.map(Result::unwrap).collect()
}

fn add_leaf(
    tree: &mut Tree,
    lower: Option<&[u8]>,
    upper: Option<&[u8]>,
    keys: &[&[u8]],
) -> ChildRef {
    let id = tree.leaves.alloc_id().unwrap();
    let fences = Fences {
        lower: lower.map_or(Fence::Unbounded, Fence::Key),
        upper: upper.map_or(Fence::Unbounded, Fence::Key),
    };
    let mut bytes = vec![0; tree.config.leaf_capacity];
    let page = LeafNode::init_with_fences(&mut bytes, fences).unwrap();
    for key in keys {
        page.upsert(key, bf_tree_leaf_node::RecordState::Insert(&value_of(key)))
            .unwrap();
    }
    tree.leaves.overwrite(id, &mut bytes).unwrap();
    ChildRef::Leaf(id)
}

fn add_inner(tree: &mut Tree, first: ChildRef, entries: &[(&[u8], ChildRef)]) -> ChildRef {
    let id = tree
        .inner
        .alloc_with(|bytes| {
            let node = InnerNode::init(bytes, first)?;
            entries
                .iter()
                .try_for_each(|&(key, child)| node.try_insert(key, child))
        })
        .unwrap();
    ChildRef::Inner(id)
}

/// Root separators `f` and `m` over three leaves.
fn two_level() -> Tree {
    let mut tree = empty_tree();
    let l0 = add_leaf(&mut tree, None, Some(b"f"), &[b"a", b"c", b"e"]);
    let l1 = add_leaf(&mut tree, Some(b"f"), Some(b"m"), &[b"f", b"h"]);
    let l2 = add_leaf(&mut tree, Some(b"m"), None, &[b"m", b"q", b"z"]);
    let root = add_inner(&mut tree, l0, &[(b"f", l1), (b"m", l2)]);
    tree.set_root(root);
    tree
}

/// Root separator `m` over inner nodes `[f]` and `[t]` and four leaves.
fn three_level() -> Tree {
    let mut tree = empty_tree();
    let l0 = add_leaf(&mut tree, None, Some(b"f"), &[b"a", b"e"]);
    let l1 = add_leaf(&mut tree, Some(b"f"), Some(b"m"), &[b"f", b"lz"]);
    let l2 = add_leaf(&mut tree, Some(b"m"), Some(b"t"), &[b"m", b"s"]);
    let l3 = add_leaf(&mut tree, Some(b"t"), None, &[b"t", b"zz"]);
    let left = add_inner(&mut tree, l0, &[(b"f", l1)]);
    let right = add_inner(&mut tree, l2, &[(b"t", l3)]);
    let root = add_inner(&mut tree, left, &[(b"m", right)]);
    tree.set_root(root);
    tree
}

/// Stamp raw page bytes with `leaf` and seal their checksum, as
/// `write_through` does, for fixtures that write the store directly.
fn stamp(bytes: &mut [u8], leaf: u64) {
    let seq = bf_tree_leaf_node::raw_header_stamps(bytes).map_or(0, |(seq, _)| seq);
    let page = LeafNode::from_bytes_mut(bytes);
    page.seal(LeafId::new(leaf).unwrap(), seq).unwrap();
}

/// Recompute the raw CRC32C at bytes `28..32` after tampering with raw page
/// bytes in corruption tests.
fn reseal_raw(bytes: &mut [u8]) {
    let crc = crc32c::crc32c(&bytes[..28]);
    let crc = crc32c::crc32c_append(crc, &[0; 4]);
    let crc = crc32c::crc32c_append(crc, &bytes[32..]);
    bytes[28..32].copy_from_slice(&crc.to_le_bytes());
}
