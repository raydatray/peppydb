use super::*;

#[test]
fn removal_releases_slots_and_compaction_recovers_payloads() {
    for order in [[0, 1, 2, 3], [3, 2, 1, 0], [1, 3, 0, 2]] {
        let mut storage = [0; 128];
        let page = Page::init(&mut storage).unwrap();
        let states = [
            RecordState::Insert(b"123"),
            RecordState::Delete,
            RecordState::Cache(b"456"),
            RecordState::Phantom,
        ];
        for (index, state) in states.into_iter().enumerate() {
            page.upsert(&[b'a' + index as u8], state).unwrap();
        }
        let before = page.as_bytes().to_vec();
        assert_eq!(page.remove(b""), Err(PageError::EmptyKey));
        assert_eq!(page.remove(b"missing"), Ok(false));
        assert_eq!(page.as_bytes(), before);
        let mut holes = 0;
        for index in order {
            let free = page.free_bytes();
            let key = [b'a' + index as u8];
            assert_eq!(page.remove(&key), Ok(true));
            assert_eq!(page.free_bytes(), free + 8);
            holes += 1 + states[index].value().map_or(0, <[u8]>::len);
            assert_eq!(page.reclaimable_bytes(), holes);
            let before = page.as_bytes().to_vec();
            assert_eq!(page.remove(&key), Ok(false));
            assert_eq!(page.as_bytes(), before);
            assert_eq!(page.get(&key), None);
        }
        assert!(page.is_empty());
        assert_eq!(page.compact(), holes);
        assert_eq!(page.free_bytes(), 96);
        assert_eq!(page.reclaimable_bytes(), 0);
        assert_eq!(page.compact(), 0);
    }
}

#[test]
fn fragmented_insertion_fails_without_implicit_compaction() {
    let mut storage = [0; 64];
    let page = Page::init(&mut storage).unwrap();
    page.upsert(b"a", RecordState::Insert(&[7; 23])).unwrap();
    page.remove(b"a").unwrap();
    assert_eq!(page.free_bytes(), 8);
    let before = page.as_bytes().to_vec();
    assert_eq!(
        page.upsert(b"b", RecordState::Insert(b"")),
        Err(PageError::PageFull)
    );
    assert_eq!(page.as_bytes(), before);
    assert_eq!(page.compact(), 24);
    page.upsert(b"b", RecordState::Insert(&[9; 23])).unwrap();
    assert_eq!(page.free_bytes(), 0);
}

#[test]
fn compaction_reclaims_deleted_values_and_preserves_metadata() {
    let mut storage = [0; 128];
    let page = Page::init(&mut storage).unwrap();
    for (key, state) in [
        (b"a", RecordState::Insert(b"live")),
        (b"b", RecordState::Insert(b"reclaimed")),
        (b"c", RecordState::Cache(b"cached")),
        (b"d", RecordState::Phantom),
        (b"e", RecordState::Delete),
    ] {
        page.upsert(key, state).unwrap();
    }
    page.upsert(b"b", RecordState::Delete).unwrap();
    let flags = page.header().count_and_flags.get() | 0x3000;
    page.header_mut().count_and_flags.set(flags);
    page.as_mut_bytes()[16..32].fill(0xa5);
    page.remove(b"a").unwrap();
    let metadata = page.as_bytes()[6..32].to_vec();
    let records: Vec<_> = page
        .iter()
        .map(|record| {
            (
                record.key.to_vec(),
                record.state.kind(),
                record.state.value().map(<[u8]>::to_vec),
            )
        })
        .collect();
    let free = page.free_bytes();
    // 5 bytes from removed `a` ("a" + "live") + 9 bytes from deleted `b` ("reclaimed").
    assert_eq!(page.reclaimable_bytes(), 14);
    assert_eq!(page.compact(), 14);
    assert_eq!(page.free_bytes(), free + 14);
    assert_eq!(page.reclaimable_bytes(), 0);
    assert_eq!(&page.as_bytes()[6..32], metadata);
    assert_eq!(read_u16(page.as_bytes(), 0), 0x3004);
    let actual: Vec<_> = page
        .iter()
        .map(|record| {
            (
                record.key.to_vec(),
                record.state.kind(),
                record.state.value().map(<[u8]>::to_vec),
            )
        })
        .collect();
    assert_eq!(actual, records);
    assert_eq!(read_u16(page.as_bytes(), 36), 0);
    assert_eq!(page.get(b"b").unwrap().state, RecordState::Delete);
    assert_eq!(page.compact(), 0);
}
