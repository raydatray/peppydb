use std::sync::atomic::AtomicU8;

use bf_tree_page::{PageError, RecordState};

use super::*;

#[test]
fn a_new_mini_page_is_empty_and_unfenced() {
    let mut bytes = vec![0xff; 128];
    let mini = MiniPageMut::init(&mut bytes);
    assert!(mini.page().is_empty());
    assert!(mini.page().fences().is_none());
    assert!(
        MiniPage::from_atomic(AtomicU8::from_mut_slice(&mut bytes))
            .page()
            .is_empty()
    );
}

#[test]
fn lookup_marking_answers_per_kind_and_marks_exactly_the_hit_slot() {
    let cases = [
        (&b"a"[..], Lookup::Found(b"1"), Some(0)),
        (b"b", Lookup::Absent, Some(1)),
        (b"c", Lookup::Found(b"3"), Some(2)),
        (b"d", Lookup::Absent, Some(3)),
        (b"e", Lookup::Miss, None),
        (b"", Lookup::Miss, None),
    ];
    for (key, answer, slot) in cases {
        let mut bytes = vec![0; 256];
        let mut mini = MiniPageMut::init(&mut bytes);
        let page = mini.page_mut();
        page.try_insert_record(b"a", RecordState::Insert(b"1"))
            .unwrap();
        page.try_insert_record(b"b", RecordState::Delete).unwrap();
        page.try_insert_record(b"c", RecordState::Cache(b"3"))
            .unwrap();
        page.try_insert_record(b"d", RecordState::Phantom).unwrap();
        let mini = MiniPage::from_atomic(AtomicU8::from_mut_slice(&mut bytes));

        assert_eq!(mini.lookup_marking(key), answer);
        let set: Vec<_> = mini
            .page()
            .iter_marked()
            .enumerate()
            .filter_map(|(i, (_, marked))| marked.then_some(i))
            .collect();
        assert_eq!(set, slot.into_iter().collect::<Vec<_>>(), "key {key:?}");
    }
}

fn kind_of(mini: MiniPage<'_>, key: &[u8]) -> Option<(bf_tree_page::RecordKind, Option<Vec<u8>>)> {
    let index = mini.page().find_index(key).unwrap()?;
    let state = mini.page().record_at(index).state;
    Some((state.kind(), state.value().map(<[u8]>::to_vec)))
}

#[test]
fn apply_follows_the_record_table_cell_by_cell() {
    let incoming = [
        RecordState::Insert(b"new"),
        RecordState::Delete,
        RecordState::Cache(b"new"),
        RecordState::Phantom,
    ];
    let buffered = [
        None,
        Some(RecordState::Insert(b"old")),
        Some(RecordState::Delete),
        Some(RecordState::Cache(b"old")),
        Some(RecordState::Phantom),
    ];
    for state in incoming {
        for before in buffered {
            let mut bytes = vec![0; 256];
            let mut mini = MiniPageMut::init(&mut bytes);
            if let Some(before) = before {
                mini.apply(b"k", before).unwrap();
            }
            let dirty_before = before.is_some_and(|b| b.kind().is_dirty());
            let skip = dirty_before && !state.kind().is_dirty();

            let result = mini.apply(b"k", state).unwrap();
            let expected = if skip {
                (Apply::SkippedDirty, before.unwrap())
            } else {
                (Apply::Applied, state)
            };
            assert_eq!(result, expected.0, "{state:?} over {before:?}");
            let value = expected.1.value().map(<[u8]>::to_vec);
            assert_eq!(
                kind_of(mini.as_ref(), b"k"),
                Some((expected.1.kind(), value))
            );
            assert_eq!(mini.page().len(), 1);
        }
    }
}

#[test]
fn apply_errors_leave_the_page_unchanged() {
    let mut bytes = vec![0; 64];
    let mut mini = MiniPageMut::init(&mut bytes);
    mini.apply(b"a", RecordState::Insert(&[1; 16])).unwrap();
    let before = bytes.clone();
    let mut mini = MiniPageMut::from_bytes(&mut bytes);
    assert_eq!(
        mini.apply(b"b", RecordState::Insert(&[2; 16])),
        Err(PageError::PageFull)
    );
    assert_eq!(
        mini.apply(b"b", RecordState::Insert(&[2; 40])),
        Err(PageError::RecordTooLarge)
    );
    assert_eq!(
        mini.apply(b"", RecordState::Delete),
        Err(PageError::EmptyKey)
    );
    assert_eq!(bytes, before);
}

#[test]
fn reference_bits_follow_their_slots_through_insertions() {
    let mut bytes = vec![0; 512];
    let mut mini = MiniPageMut::init(&mut bytes);
    for key in [b"m", b"c", b"x"] {
        mini.apply(key, RecordState::Cache(b"v")).unwrap();
    }
    // Mark "m" and "x".
    assert_eq!(mini.as_ref().lookup_marking(b"m"), Lookup::Found(b"v"));
    assert_eq!(mini.as_ref().lookup_marking(b"x"), Lookup::Found(b"v"));

    // Inserting before them moves their slots and their bits up.
    for key in [b"a", b"d", b"n"] {
        mini.apply(key, RecordState::Insert(b"w")).unwrap();
    }
    let marked: Vec<_> = mini
        .page()
        .iter_marked()
        .filter(|&(_, marked)| marked)
        .map(|(r, _)| r.key.to_vec())
        .collect();
    assert_eq!(marked, [b"m".to_vec(), b"x".to_vec()]);

    // Replacements and compaction keep reference bits.
    mini.apply(b"m", RecordState::Insert(b"")).unwrap();
    mini.compact();
    let marked: Vec<_> = mini
        .page()
        .iter_marked()
        .filter(|&(_, marked)| marked)
        .map(|(r, _)| r.key.to_vec())
        .collect();
    assert_eq!(marked, [b"m".to_vec(), b"x".to_vec()]);
}

#[test]
fn copy_into_keeps_dirty_records_and_drops_cold_clean_ones_only_when_asked() {
    let mut bytes = vec![0; 512];
    let mut mini = MiniPageMut::init(&mut bytes);
    let records = [
        (&b"a"[..], RecordState::Insert(b"1")),
        (b"b", RecordState::Delete),
        (b"c", RecordState::Cache(b"hot")),
        (b"d", RecordState::Cache(b"cold")),
        (b"e", RecordState::Phantom),
    ];
    for (key, state) in records {
        mini.apply(key, state).unwrap();
    }
    mini.as_ref().lookup_marking(b"c");

    let keys = |page: MiniPage<'_>| -> Vec<Vec<u8>> {
        page.page().iter().map(|r| r.key.to_vec()).collect()
    };

    let mut all = vec![0; 1024];
    let copy = mini.as_ref().copy_into(&mut all, false);
    assert_eq!(
        keys(copy.as_ref()),
        [b"a", b"b", b"c", b"d", b"e"].map(|k| k.to_vec())
    );

    let mut kept = vec![0; 256];
    let copy = mini.as_ref().copy_into(&mut kept, true);
    assert_eq!(keys(copy.as_ref()), [b"a", b"b", b"c"].map(|k| k.to_vec()));
    assert!(copy.page().iter_marked().all(|(_, marked)| !marked));

    let dirty: Vec<_> = mini.as_ref().dirty().map(|r| r.key.to_vec()).collect();
    assert_eq!(dirty, [b"a".to_vec(), b"b".to_vec()]);
}

#[test]
fn a_mini_lives_in_a_circular_buffer_block() {
    use bf_tree_circular_buffer::{CircularBuffer, Kind};

    let buffer = CircularBuffer::new(1024, &[64, 128], 0).unwrap();
    let mut block = buffer.alloc(64, Kind::Mini, leaf(3)).unwrap();
    let mut mini = MiniPageMut::init(block.as_mut());
    mini.apply(b"k", RecordState::Cache(b"v")).unwrap();
    assert_eq!(
        MiniPage::from_block(&block).lookup_marking(b"k"),
        Lookup::Found(b"v")
    );
    assert!(
        MiniPage::from_block(&block)
            .page()
            .iter_marked()
            .next()
            .unwrap()
            .1
    );

    let mut grown = buffer.alloc(128, Kind::Mini, leaf(3)).unwrap();
    MiniPage::from_block(&block).copy_into(grown.as_mut(), true);
    assert_eq!(
        MiniPage::from_block(&grown).lookup_marking(b"k"),
        Lookup::Found(b"v")
    );
    assert_eq!(MiniPage::from_block(&grown).page().capacity(), 128);

    buffer.free(block);
    buffer.free(grown);
    assert_eq!(buffer.used(), 0);
}
