use super::*;

#[test]
fn mem_satisfies_contract() {
    crate::contract::verify(|| {
        Box::new(MemStore::new(crate::contract::contract_superblock()).unwrap())
    });
}

#[test]
fn sim_satisfies_contract() {
    crate::contract::verify(|| {
        Box::new(SimStore::new(crate::contract::contract_superblock()).unwrap())
    });
}

#[test]
fn file_satisfies_contract() {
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

    crate::contract::verify(|| {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::create(
            dir.path().join("store.bf"),
            crate::contract::contract_superblock(),
        )
        .unwrap();
        Box::new(Owned { store, _dir: dir })
    });
}
