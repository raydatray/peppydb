//! Shared behavioral contract every [`PageStore`] backend must satisfy.
//!
//! Each backend crate calls [`verify`] from its unit tests with a factory that
//! produces a fresh empty store with `page_size = CONTRACT_PAGE_SIZE`.

use crate::{PageNumber, PageStore, State, StoreError, Superblock};

/// Page size used by [`verify`].
pub const CONTRACT_PAGE_SIZE: usize = 128;

/// Standard superblock used by [`verify`].
pub fn contract_superblock() -> Superblock {
    Superblock {
        page_size: CONTRACT_PAGE_SIZE,
        inner_capacity: 128,
        max_key_len: 8,
        max_value_len: 16,
    }
}

fn page(raw: u64) -> PageNumber {
    PageNumber::new(raw).unwrap()
}

fn page_image(fill: u8) -> Vec<u8> {
    let mut bytes = vec![fill; CONTRACT_PAGE_SIZE];
    bytes[2..4].copy_from_slice(&(CONTRACT_PAGE_SIZE as u16).to_le_bytes());
    bytes
}

/// Run the full [`PageStore`] contract suite against stores created by
/// `factory`.
pub fn verify(factory: impl Fn() -> Box<dyn PageStore>) {
    new_stores_are_empty_and_describe_themselves(factory().as_ref());
    alloc_hands_out_dense_zeroed_pages(factory().as_ref());
    writes_round_trip_independently_per_page(factory().as_ref());
    write_batch_writes_multiple_pages(factory().as_ref());
    freed_pages_keep_their_bytes_and_are_reused_before_growth(factory().as_ref());
    freed_pages_reject_writes_and_double_frees(factory().as_ref());
    unknown_pages_are_rejected(factory().as_ref());
    buffers_must_be_exactly_one_page(factory().as_ref());
    concurrent_allocs_return_distinct_ids(factory().as_ref());
    threads_write_distinct_pages_and_read_them_back(factory().as_ref());
    commits_must_follow_the_current_checkpoint(factory().as_ref());
    a_run_reads_the_same_bytes_as_single_pages(factory().as_ref());
}

fn new_stores_are_empty_and_describe_themselves(store: &dyn PageStore) {
    assert_eq!(store.page_count(), 0);
    assert_eq!(store.page_size(), CONTRACT_PAGE_SIZE);
    assert_eq!(*store.superblock(), contract_superblock());
}

fn alloc_hands_out_dense_zeroed_pages(store: &dyn PageStore) {
    let ids: Vec<_> = (0..3).map(|_| store.alloc().unwrap()).collect();
    assert_eq!(ids, [page(0), page(1), page(2)]);
    assert_eq!(store.page_count(), 3);

    let mut buf = vec![1; CONTRACT_PAGE_SIZE];
    store.read(page(1), &mut buf).unwrap();
    assert!(buf.iter().all(|&byte| byte == 0));
}

fn writes_round_trip_independently_per_page(store: &dyn PageStore) {
    let a = store.alloc().unwrap();
    let b = store.alloc().unwrap();
    store.write(a, &page_image(0xaa)).unwrap();
    store.write(b, &page_image(0xbb)).unwrap();
    store.sync().unwrap();

    let mut buf = vec![0; CONTRACT_PAGE_SIZE];
    store.read(a, &mut buf).unwrap();
    assert_eq!(buf, page_image(0xaa));
    store.read(b, &mut buf).unwrap();
    assert_eq!(buf, page_image(0xbb));

    store.write(a, &page_image(0x11)).unwrap();
    store.read(a, &mut buf).unwrap();
    assert_eq!(buf, page_image(0x11));
    store.read(b, &mut buf).unwrap();
    assert_eq!(buf, page_image(0xbb));
}

fn write_batch_writes_multiple_pages(store: &dyn PageStore) {
    let a = store.alloc().unwrap();
    let b = store.alloc().unwrap();
    let img_a = page_image(0x33);
    let img_b = page_image(0x44);
    store.write_batch(&[(a, &img_a), (b, &img_b)]).unwrap();
    store.sync().unwrap();

    let mut buf = vec![0; CONTRACT_PAGE_SIZE];
    store.read(a, &mut buf).unwrap();
    assert_eq!(buf, img_a);
    store.read(b, &mut buf).unwrap();
    assert_eq!(buf, img_b);
}

fn freed_pages_keep_their_bytes_and_are_reused_before_growth(store: &dyn PageStore) {
    let ids: Vec<_> = (0..3).map(|_| store.alloc().unwrap()).collect();
    for &id in &ids {
        store.write(id, &page_image(0xcc)).unwrap();
    }

    store.free(ids[1]).unwrap();
    store.free(ids[0]).unwrap();
    assert_eq!(
        store.page_count(),
        3,
        "freeing does not shrink the page count"
    );

    let mut buf = vec![1; CONTRACT_PAGE_SIZE];
    store.read(ids[1], &mut buf).unwrap();
    assert_eq!(buf, page_image(0xcc), "a freed page keeps its bytes");

    assert_eq!(store.alloc().unwrap(), ids[0]);
    store.read(ids[0], &mut buf).unwrap();
    assert_eq!(buf, page_image(0xcc));
    assert_eq!(store.alloc().unwrap(), ids[1]);
    assert_eq!(store.alloc().unwrap(), page(3));
    assert_eq!(store.page_count(), 4);
}

fn freed_pages_reject_writes_and_double_frees(store: &dyn PageStore) {
    let id = store.alloc().unwrap();
    store.free(id).unwrap();

    assert_eq!(
        store.write(id, &page_image(1)),
        Err(StoreError::FreedPage(id))
    );
    assert_eq!(store.free(id), Err(StoreError::FreedPage(id)));
}

fn unknown_pages_are_rejected(store: &dyn PageStore) {
    store.alloc().unwrap();
    let mut buf = vec![0; CONTRACT_PAGE_SIZE];
    let missing = page(1);
    let far = page(u64::MAX - 1);

    assert_eq!(
        store.read(missing, &mut buf),
        Err(StoreError::UnknownPage(missing))
    );
    assert_eq!(
        store.write(missing, &buf),
        Err(StoreError::UnknownPage(missing))
    );
    assert_eq!(store.free(missing), Err(StoreError::UnknownPage(missing)));
    assert_eq!(store.read(far, &mut buf), Err(StoreError::UnknownPage(far)));
}

fn buffers_must_be_exactly_one_page(store: &dyn PageStore) {
    let id = store.alloc().unwrap();
    for len in [
        0,
        CONTRACT_PAGE_SIZE - 1,
        CONTRACT_PAGE_SIZE + 1,
        2 * CONTRACT_PAGE_SIZE,
    ] {
        let expected = Err(StoreError::BufferLength {
            expected: CONTRACT_PAGE_SIZE,
            actual: len,
        });
        let mut buf = vec![0; len];
        assert_eq!(store.read(id, &mut buf), expected);
        assert_eq!(store.write(id, &buf), expected);
    }
}

fn concurrent_allocs_return_distinct_ids(store: &dyn PageStore) {
    let ids: Vec<PageNumber> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| (0..50).map(|_| store.alloc().unwrap()).collect::<Vec<_>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });
    let mut raw: Vec<_> = ids.iter().map(|id| id.raw()).collect();
    raw.sort_unstable();
    raw.dedup();
    assert_eq!(raw.len(), 200);
    assert_eq!(store.page_count(), 200);
}

fn threads_write_distinct_pages_and_read_them_back(store: &dyn PageStore) {
    let ids: Vec<_> = (0..64).map(|_| store.alloc().unwrap()).collect();
    std::thread::scope(|scope| {
        for (thread, chunk) in ids.chunks(16).enumerate() {
            scope.spawn(move || {
                for round in 0..20u8 {
                    for (i, &id) in chunk.iter().enumerate() {
                        let fill = (thread as u8 * 64) ^ (i as u8) ^ round;
                        store.write(id, &page_image(fill)).unwrap();
                        let mut back = vec![0; CONTRACT_PAGE_SIZE];
                        store.read(id, &mut back).unwrap();
                        assert_eq!(back, page_image(fill));
                    }
                }
            });
        }
    });
}

fn commits_must_follow_the_current_checkpoint(store: &dyn PageStore) {
    assert_eq!(store.state(), State::default());
    let first = State {
        checkpoint_id: 1,
        applied_seq: 7,
        write_seq: 9,
        root: 3,
        inner_table_root: PageNumber::new(11),
        leaf_table_root: PageNumber::new(12),
    };
    store.commit(&first).unwrap();
    assert_eq!(store.state(), first);
    for id in [0, 1, 3] {
        let wrong = State {
            checkpoint_id: id,
            ..first
        };
        assert_eq!(
            store.commit(&wrong),
            Err(StoreError::CommitOrder {
                current: 1,
                got: id
            })
        );
    }
    assert_eq!(store.state(), first, "a rejected commit changes nothing");
}

fn a_run_reads_the_same_bytes_as_single_pages(store: &dyn PageStore) {
    let pages: Vec<_> = (0..10).map(|_| store.alloc().unwrap()).collect();
    for (fill, &page_number) in (1u8..).zip(&pages) {
        store.write(page_number, &page_image(fill)).unwrap();
    }
    store.free(pages[4]).unwrap();
    let mut run = vec![0; 7 * CONTRACT_PAGE_SIZE];
    store.read_run(pages[2], &mut run).unwrap();
    for (i, chunk) in run.chunks(CONTRACT_PAGE_SIZE).enumerate() {
        let mut single = vec![0; CONTRACT_PAGE_SIZE];
        store.read(pages[2 + i], &mut single).unwrap();
        assert_eq!(chunk, single, "page {}", 2 + i);
    }
    assert!(
        store
            .read_run(pages[5], &mut vec![0; 6 * CONTRACT_PAGE_SIZE])
            .is_err()
    );
    assert!(matches!(
        store.read_run(pages[0], &mut [0; CONTRACT_PAGE_SIZE + 1]),
        Err(StoreError::BufferLength { .. })
    ));
}
