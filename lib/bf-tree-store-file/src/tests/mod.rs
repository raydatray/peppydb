use bf_tree_store::{
    PAGES_OFFSET, PageNumber, PageStore, SUPERBLOCK_BYTES, State, StoreError, Superblock,
};

use super::*;

mod direct;
mod file;

fn superblock(page_size: usize) -> Superblock {
    Superblock {
        page_size,
        inner_capacity: 128,
        max_key_len: 8,
        max_value_len: 16,
    }
}

fn page(raw: u64) -> PageNumber {
    PageNumber::new(raw).unwrap()
}

fn page_image(page_size: usize, fill: u8) -> Vec<u8> {
    let mut page = vec![fill; page_size];
    page[2..4].copy_from_slice(&(page_size as u16).to_le_bytes());
    page
}

#[test]
fn satisfies_page_store_contract() {
    #[derive(Debug)]
    struct Owned {
        store: FileStore,
        _dir: tempfile::TempDir,
    }

    impl PageStore for Owned {
        fn superblock(&self) -> &Superblock {
            self.store.superblock()
        }
        fn page_size(&self) -> usize {
            self.store.page_size()
        }
        fn page_count(&self) -> u64 {
            self.store.page_count()
        }
        fn state(&self) -> State {
            self.store.state()
        }
        fn alloc(&self) -> Result<PageNumber, StoreError> {
            self.store.alloc()
        }
        fn free(&self, id: PageNumber) -> Result<(), StoreError> {
            self.store.free(id)
        }
        fn read(&self, id: PageNumber, buf: &mut [u8]) -> Result<(), StoreError> {
            self.store.read(id, buf)
        }
        fn read_run(&self, first: PageNumber, buf: &mut [u8]) -> Result<(), StoreError> {
            self.store.read_run(first, buf)
        }
        fn write(&self, id: PageNumber, buf: &[u8]) -> Result<(), StoreError> {
            self.store.write(id, buf)
        }
        fn write_batch(&self, pages: &[(PageNumber, &[u8])]) -> Result<(), StoreError> {
            self.store.write_batch(pages)
        }
        fn sync(&self) -> Result<(), StoreError> {
            self.store.sync()
        }
        fn commit(&self, state: &State) -> Result<(), StoreError> {
            self.store.commit(state)
        }
    }

    bf_tree_store::contract::verify(|| {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::create(
            dir.path().join("store.bf"),
            bf_tree_store::contract::contract_superblock(),
        )
        .unwrap();
        Box::new(Owned { store, _dir: dir })
    });
}
