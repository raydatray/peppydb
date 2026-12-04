use super::*;

#[test]
fn initialize_all_capacities_on_unaligned_buffers() {
    let capacities: Vec<usize> = if cfg!(miri) {
        vec![64, 128]
    } else {
        (64..=4096).step_by(64).collect()
    };
    for capacity in capacities {
        // Offset by one byte so the header's u64 fields are misaligned.
        let mut storage = vec![0xa5; capacity + 1];
        let page = Page::init(&mut storage[1..]).unwrap();
        assert_eq!(page.len(), 0);
        assert!(page.is_empty());
        assert_eq!(page.capacity(), capacity);
        assert_eq!(page.free_bytes(), capacity - HEADER_BYTES);
        assert_eq!(&page.as_bytes()[0..2], &[0, 0]);
        assert_eq!(&page.as_bytes()[2..4], &(capacity as u16).to_le_bytes());
        assert_eq!(
            &page.as_bytes()[4..6],
            &((capacity - 32) as u16).to_le_bytes()
        );
        assert_eq!(&page.as_bytes()[6..8], &[0, 0]);
        assert_eq!(&page.as_bytes()[8..16], &[0; 8]);
        assert!(page.as_bytes()[16..24].iter().all(|&byte| byte == 0));
        assert_eq!(&page.as_bytes()[24..28], &[0xff; 4], "no leaf");
        assert!(page.as_bytes()[28..].iter().all(|&byte| byte == 0));
        assert_eq!(storage[0], 0xa5);
    }
}

#[test]
fn invalid_initialization_preserves_bytes() {
    for capacity in [0, 1, 16, 32, 63, 65, 96, 1000, 4095, 4097, 4160, 8192] {
        let mut storage = vec![0xa5; capacity];
        assert_eq!(
            Page::init(&mut storage).err(),
            Some(PageError::InvalidCapacity)
        );
        assert_eq!(storage, vec![0xa5; capacity]);
    }
}

#[test]
fn errors_implement_std_error_with_messages() {
    let cases = [
        (
            PageError::InvalidCapacity,
            "page capacity must be a multiple of 64 from 64 through 4096 bytes",
        ),
        (PageError::EmptyKey, "key must not be empty"),
        (
            PageError::RecordTooLarge,
            "record does not fit in an empty page",
        ),
        (
            PageError::PageFull,
            "page has insufficient free space for the record",
        ),
    ];
    for (error, message) in cases {
        let error: &dyn std::error::Error = &error;
        assert_eq!(error.to_string(), message);
    }
}

#[test]
fn seal_stamps_leaf_write_seq_and_detects_any_flipped_byte() {
    use bf_tree_node_id::LeafId;

    let mut bytes = vec![0; 256];
    let page = Page::init(&mut bytes).unwrap();
    assert_eq!(page.leaf(), None);
    for raw in [0, 1, 4096, u64::from(u32::MAX) - 1] {
        let leaf = LeafId::new(raw).unwrap();
        page.seal(leaf, 41).unwrap();
        assert_eq!(page.leaf(), Some(leaf));
        assert_eq!(page.write_seq(), 41);
    }
    let stamped = page.leaf();
    for raw in [u64::from(u32::MAX), u64::from(u32::MAX) + 1, u64::MAX - 1] {
        assert_eq!(
            page.seal(LeafId::new(raw).unwrap(), 99),
            Err(PageError::LeafIdTooLarge)
        );
        assert_eq!(page.leaf(), stamped, "a rejected stamp changes nothing");
        assert_eq!(page.write_seq(), 41);
    }

    let unbounded = Fences {
        lower: Fence::Key(&b"a"[..]),
        upper: Fence::Unbounded,
    };
    let mut bytes = vec![0; 256];
    let page = Page::init_with_fences(&mut bytes, unbounded).unwrap();
    page.upsert(b"b", RecordState::Insert(b"value")).unwrap();
    assert!(
        !crate::verify_stored_checksum(&page.as_bytes()),
        "a fresh page is not sealed"
    );
    page.seal(LeafId::new(7).unwrap(), 41).unwrap();
    assert!(crate::verify_stored_checksum(&bytes));
    assert_eq!(
        crate::raw_header_stamps(&bytes),
        Some((41, Some(LeafId::new(7).unwrap())))
    );
    assert_eq!(
        crate::raw_header_stamps(&[0; 32]),
        Some((0, Some(LeafId::new(0).unwrap())))
    );
    assert_eq!(crate::raw_header_stamps(&[0; 31]), None);

    // Header, slot directory, free gap, and payload bytes are all covered.
    for index in 0..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[index] ^= 0x10;
        assert!(!crate::verify_stored_checksum(&damaged), "byte {index}");
    }
    assert!(!crate::verify_stored_checksum(&bytes[..16]), "too short");
    assert!(
        !crate::verify_stored_checksum(&[0; 256]),
        "a zero page fails"
    );
}

#[test]
fn split_outputs_inherit_leaf_and_write_seq_and_clear_checksum() {
    use bf_tree_node_id::LeafId;

    let unbounded = Fences {
        lower: Fence::Unbounded,
        upper: Fence::Unbounded,
    };
    let mut left = vec![0; 128];
    let mut right = vec![0; 128];
    let page = Page::init_with_fences(&mut left, unbounded).unwrap();
    for key in [&b"a"[..], b"b", b"c"] {
        page.upsert(key, RecordState::Insert(b"0123456789"))
            .unwrap();
    }
    let leaf = LeafId::new(3).unwrap();
    page.seal(leaf, 41).unwrap();
    page.upsert(b"a", RecordState::Insert(b"")).unwrap();
    page.compact();
    assert_eq!(page.write_seq(), 41, "compaction keeps write_seq");
    assert_eq!(&page.as_bytes()[16..24], &41u64.to_le_bytes());

    let split = page
        .merge_batch_split(&mut right, [live(b"d", b"0123456789")].into_iter())
        .unwrap();
    assert_eq!(split.right.leaf(), Some(leaf));
    assert_eq!(split.right.write_seq(), 41);
    assert_eq!(page.write_seq(), 41);
    assert_eq!(&split.right.as_bytes()[28..32], &[0; 4]);
    assert_eq!(&page.as_bytes()[28..32], &[0; 4]);
    assert!(!crate::verify_stored_checksum(&split.right.as_bytes()));
    assert!(!crate::verify_stored_checksum(&page.as_bytes()));
}
