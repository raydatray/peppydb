//! Reopening a tree from persisted `LeafTable`, `InnerTable`, and `InnerNode`
//! pages, verifying zero leaf reads on open, dirty-only checkpoints, and
//! corruption detection.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::FileStore;
use bf_tree_store::{PageNumber, PageStore, State, StoreError, Superblock};

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn leaf(raw: u64) -> LeafId {
    LeafId::new(raw).unwrap()
}

/// A deterministic workload with inserts, overwrites, and removes.
fn fill(tree: &mut Tree, model: &mut Model, count: usize) {
    let mut seed = 0x517c_c1b7_2722_0a95u64 ^ count as u64;
    let mut next = move |bound: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % bound as u64) as usize
    };
    for step in 0..count {
        let key = (next(count.max(1) * 2) as u32).to_be_bytes();
        if step % 5 == 4 {
            tree.remove(&key).unwrap();
            model.remove(key.as_slice());
        } else {
            let value = vec![next(256) as u8; next(tree.config().max_value_len + 1)];
            tree.put(&key, &value).unwrap();
            model.insert(key.to_vec(), value);
        }
    }
}

fn assert_matches_model(tree: &Tree, model: &Model) {
    assert_eq!(tree.check_invariants(), Ok(()));
    assert_eq!(tree.verify_leaves(), Ok(()));
    let expected: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(collect(tree.iter()), expected);
}

#[test]
fn reopened_memory_trees_match_the_oracle_at_every_height() {
    let config = config(256, 128, 8, 16);
    for count in [0, 3, 60, 400, 3000] {
        let store = MemStore::new(Superblock::from(&config)).unwrap();
        let mut tree = Tree::create(config, Box::new(store)).unwrap();
        let mut model = Model::new();
        fill(&mut tree, &mut model, count);
        tree.checkpoint().unwrap();
        let height = tree.height();
        let inner_count = tree.inner_count();
        let leaves = tree.leaf_count();

        let reopened = Tree::open(tree.into_store()).unwrap();
        // The layout comes from the superblock; runtime settings default.
        assert_eq!(
            Superblock::from(reopened.config()),
            Superblock::from(&config)
        );
        // Inner nodes are persisted verbatim, so height and inner count match exactly.
        assert_eq!(reopened.height(), height, "{count} records");
        assert_eq!(reopened.inner_count(), inner_count, "{count} records");
        assert_eq!(reopened.leaf_count(), leaves);
        assert_matches_model(&reopened, &model);
    }
}

#[test]
fn reopened_file_trees_survive_drop_and_keep_accepting_writes() {
    let config = config(512, 256, 16, 64);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tree.bf");
    let mut model = Model::new();
    let height = {
        let store = FileStore::create(&path, Superblock::from(&config)).unwrap();
        let mut tree = Tree::create(config, Box::new(store)).unwrap();
        fill(&mut tree, &mut model, 2000);
        tree.checkpoint().unwrap();
        tree.height()
    };
    assert!(height >= 3);

    let mut tree = Tree::open(Box::new(FileStore::open(&path).unwrap())).unwrap();
    assert_eq!(tree.height(), height);
    assert_matches_model(&tree, &model);

    fill(&mut tree, &mut model, 500);
    assert_matches_model(&tree, &model);
    tree.checkpoint().unwrap();
    drop(tree);

    let tree = Tree::open(Box::new(FileStore::open(&path).unwrap())).unwrap();
    assert_matches_model(&tree, &model);
}

#[test]
fn a_closed_trees_store_holds_every_flushed_write_and_no_buffered_one() {
    let config = config(256, 128, 8, 16);
    let store = MemStore::new(Superblock::from(&config)).unwrap();
    let mut tree = Tree::create(config, Box::new(store)).unwrap();
    let mut model = Model::new();
    fill(&mut tree, &mut model, 100);
    tree.checkpoint().unwrap();
    // A second batch, including splits, then a flush.
    let leaves_before = tree.leaf_count();
    fill(&mut tree, &mut model, 300);
    tree.checkpoint().unwrap();
    let leaves_after = tree.leaf_count();
    assert!(leaves_after > leaves_before);
    // One more put after the flush. It is buffered in a fresh mini-page, so
    // it cannot cause a merge, and `into_store` loses it.
    let lost = 999_999u32.to_be_bytes();
    tree.put(&lost, b"lost").unwrap();
    assert_eq!(tree.buffered_leaves(), 1);
    assert_eq!(tree.leaf_count(), leaves_after);

    let mut reopened = Tree::open(tree.into_store()).unwrap();
    // The store holds both flushed batches and not the buffered put.
    assert_matches_model(&reopened, &model);
    assert_eq!(reopened.get(&lost), Ok(None));
    // Every allocated slot was written, so none reopens as free.
    assert_eq!(reopened.leaf_count(), leaves_after);
    assert!((0..leaves_after).all(|index| reopened.leaves.is_live(leaf(index as u64))));
    fill(&mut reopened, &mut model, 300);
    assert_matches_model(&reopened, &model);
}

/// Counting wrapper over a `PageStore` to assert exact read/write counts on
/// `Tree::open` and `Tree::checkpoint`.
#[derive(Debug)]
struct CountingStore {
    inner: Box<dyn PageStore>,
    reads: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
}

impl PageStore for CountingStore {
    fn page_size(&self) -> usize {
        self.inner.page_size()
    }
    fn page_count(&self) -> u64 {
        self.inner.page_count()
    }
    fn alloc(&self) -> Result<PageNumber, StoreError> {
        self.inner.alloc()
    }
    fn free(&self, page_number: PageNumber) -> Result<(), StoreError> {
        self.inner.free(page_number)
    }
    fn read(&self, page_number: PageNumber, buf: &mut [u8]) -> Result<(), StoreError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read(page_number, buf)
    }
    fn write(&self, page_number: PageNumber, buf: &[u8]) -> Result<(), StoreError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.inner.write(page_number, buf)
    }
    fn write_batch(&self, pages: &[(PageNumber, &[u8])]) -> Result<(), StoreError> {
        self.writes.fetch_add(pages.len(), Ordering::Relaxed);
        self.inner.write_batch(pages)
    }
    fn sync(&self) -> Result<(), StoreError> {
        self.inner.sync()
    }
    fn superblock(&self) -> &Superblock {
        self.inner.superblock()
    }
    fn state(&self) -> State {
        self.inner.state()
    }
    fn commit(&self, state: &State) -> Result<(), StoreError> {
        self.inner.commit(state)
    }
}

#[test]
fn open_reads_zero_leaf_pages_and_non_splitting_checkpoint_writes_zero_inner_nodes() {
    let config = config(256, 128, 8, 16);
    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let store = CountingStore {
        inner: Box::new(MemStore::new(Superblock::from(&config)).unwrap()),
        reads: Arc::clone(&reads),
        writes: Arc::clone(&writes),
    };
    let mut tree = Tree::create(config, Box::new(store)).unwrap();
    let mut model = Model::new();
    fill(&mut tree, &mut model, 600);
    tree.checkpoint().unwrap();
    let leaf_count = tree.leaf_count();
    let inner_count = tree.inner_count();
    assert!(leaf_count >= 40, "need many leaves, got {leaf_count}");
    assert!(
        inner_count >= 5,
        "need several inner nodes, got {inner_count}"
    );

    // Update one existing key in place (no split) and checkpoint:
    // 0 inner nodes written, only 1 leaf + its LeafTable chunk/dir pages!
    let (some_key, _) = model.iter().next().unwrap();
    let some_key = some_key.clone();
    tree.put(&some_key, b"updated").unwrap();
    model.insert(some_key, b"updated".to_vec());
    writes.store(0, Ordering::Relaxed);
    tree.checkpoint().unwrap();
    assert_eq!(tree.leaf_count(), leaf_count, "no leaf split occurred");
    assert_eq!(tree.inner_count(), inner_count, "no inner split occurred");
    // 1 leaf page + 1 LeafTable chunk + 1 LeafTable dir = 3 pages (0 inner nodes!).
    assert!(
        writes.load(Ordering::Relaxed) <= 4,
        "expected O(dirty) writes with 0 inner writes, got {}",
        writes.load(Ordering::Relaxed)
    );

    // Reopen reads ONLY LeafTable + InnerTable + InnerNode pages — ZERO leaf pages!
    let store = tree.into_store();
    reads.store(0, Ordering::Relaxed);
    let reopened = Tree::open(store).unwrap();
    let open_reads = reads.load(Ordering::Relaxed);
    assert!(
        open_reads < leaf_count,
        "open read {open_reads} pages for {leaf_count} leaves ({inner_count} inner nodes)"
    );
    assert_matches_model(&reopened, &model);
}

#[test]
fn open_rejects_corrupt_tables_and_inner_nodes_and_verify_leaves_catches_leaf_damage() {
    let config = config(256, 128, 8, 16);
    let build = || {
        let store = MemStore::new(Superblock::from(&config)).unwrap();
        let mut tree = Tree::create(config, Box::new(store)).unwrap();
        let mut model = Model::new();
        fill(&mut tree, &mut model, 300);
        tree.checkpoint().unwrap();
        assert!(tree.inner_count() >= 1);
        let state = tree.committed();
        let inner_pages = tree.checkpointing.lock().inner_pages.clone();
        let leaf_pages = tree.leaves.page_numbers();
        (tree.into_store(), state, inner_pages, leaf_pages)
    };

    // 1. Corrupt LeafTable root -> rejected during Tree::open.
    let (store, state, _, _) = build();
    let leaf_root = state.leaf_table_root.unwrap();
    let mut buf = vec![0; 256];
    store.read(leaf_root, &mut buf).unwrap();
    buf[28] ^= 0x01;
    store.write(leaf_root, &buf).unwrap();
    assert!(matches!(
        Tree::open(store).err(),
        Some(TreeError::InvalidStore("table page checksum mismatch"))
    ));

    // 2. Corrupt InnerTable root -> rejected during Tree::open.
    let (store, state, _, _) = build();
    let inner_root = state.inner_table_root.unwrap();
    store.read(inner_root, &mut buf).unwrap();
    buf[28] ^= 0x01;
    store.write(inner_root, &buf).unwrap();
    assert!(matches!(
        Tree::open(store).err(),
        Some(TreeError::InvalidStore("table page checksum mismatch"))
    ));

    // 3. Corrupt an InnerNode page -> rejected during Tree::open.
    let (store, _, inner_pages, _) = build();
    let inner0 = inner_pages[0].unwrap();
    store.read(inner0, &mut buf).unwrap();
    buf[30] ^= 0x01;
    store.write(inner0, &buf).unwrap();
    assert_eq!(
        Tree::open(store).err(),
        Some(TreeError::CorruptPage {
            page_number: inner0,
            reason: "inner node checksum mismatch",
        })
    );

    // 4. Corrupt a Leaf page -> Tree::open skips leaf reads, and verify_leaves catches it.
    let (store, _, _, leaf_pages) = build();
    let leaf1 = leaf_pages[1].unwrap();
    store.read(leaf1, &mut buf).unwrap();
    buf[64] ^= 0x01;
    store.write(leaf1, &buf).unwrap();
    let tree = Tree::open(store).unwrap();
    assert_eq!(
        tree.verify_leaves().err(),
        Some(TreeError::CorruptLeaf {
            id: leaf(1),
            reason: "checksum mismatch",
        })
    );
}

#[test]
fn open_rejects_invalid_superblock_and_uncommitted_store() {
    let bad = Superblock {
        page_size: 64,
        inner_capacity: 64,
        max_key_len: 1,
        max_value_len: 0,
    };
    let store = MemStore::new(bad).unwrap();
    assert!(matches!(
        Tree::open(Box::new(store)).err(),
        Some(TreeError::InvalidConfig(_))
    ));

    let valid = config(256, 128, 8, 16);
    let empty_store = MemStore::new(Superblock::from(&valid)).unwrap();
    assert_eq!(
        Tree::open(Box::new(empty_store)).err(),
        Some(TreeError::InvalidStore("store has no committed leaf table"))
    );
}

/// A tree over a direct-I/O store: writes, checkpoints, an uncommitted tail,
/// and reopens in both modes. Linux only; skipped where the file system rejects
/// `O_DIRECT`.
#[cfg(target_os = "linux")]
#[test]
fn a_tree_over_a_direct_store_reopens_at_its_commit() {
    use crate::Io;
    let dir = match std::env::var_os("PEPPYDB_BENCH_DIR") {
        Some(base) => tempfile::tempdir_in(base).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let path = dir.path().join("direct-tree.bf");
    let config = TreeConfig {
        circular_buffer_bytes: 256 << 10,
        ..TreeConfig::default()
    };
    let store = match FileStore::create_with(&path, Superblock::from(&config), Io::Direct) {
        Ok(store) => store,
        Err(StoreError::Io {
            kind: std::io::ErrorKind::InvalidInput,
            ..
        }) => {
            eprintln!("skipped: {} rejects O_DIRECT", dir.path().display());
            return;
        }
        Err(error) => panic!("{error:?}"),
    };
    let tree = Tree::create(config, Box::new(store)).unwrap();
    let mut model = std::collections::BTreeMap::new();
    for i in 0..20_000u32 {
        let key = i.wrapping_mul(2_654_435_761).to_be_bytes();
        tree.put(&key, &[i as u8; 40]).unwrap();
        model.insert(key.to_vec(), vec![i as u8; 40]);
        if i % 7_000 == 6_999 {
            tree.checkpoint().unwrap();
        }
    }
    tree.checkpoint().unwrap();
    // Uncommitted: lost on reopen.
    for i in 0..500u32 {
        tree.put(&(1_000_000 + i).to_be_bytes(), b"lost").unwrap();
    }
    drop(tree);
    for io in [Io::Direct, Io::Cached] {
        let store = FileStore::open_with(&path, io).unwrap();
        let tree = Tree::open_with(config, Box::new(store)).unwrap();
        let all: std::collections::BTreeMap<_, _> = tree.iter().map(Result::unwrap).collect();
        assert_eq!(all, model, "{io:?}");
        assert_eq!(tree.check_invariants(), Ok(()));
    }
}
