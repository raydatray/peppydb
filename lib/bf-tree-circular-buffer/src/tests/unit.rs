//! Focused unit tests for behavior outside the randomized differential model:
//! configuration validation, `has_room`, lock-free `in_second_chance`,
//! `Block` layout/Send, drop-leak soundness, and panic guards.

use std::panic::{AssertUnwindSafe, catch_unwind};

use super::*;

const H: usize = BLOCK_HEADER_BYTES;

#[test]
fn configuration_errors() {
    let invalid = |capacity, classes: &[usize], percent| {
        CircularBuffer::new(capacity, classes, percent).unwrap_err()
    };

    assert!(matches!(
        invalid(1024, &[], 0),
        CircularBufferError::InvalidClasses(_)
    ));
    assert_eq!(
        invalid(1024, &[0, 64], 0),
        CircularBufferError::ClassTooSmall(0)
    );
    assert_eq!(
        invalid(1024, &[8, 64], 0),
        CircularBufferError::ClassTooSmall(8)
    );
    assert_eq!(
        invalid(1024, &[20, 64], 0),
        CircularBufferError::UnalignedClass(20)
    );
    let too_large = MAX_CLASS_BYTES + BLOCK_HEADER_BYTES;
    assert_eq!(
        invalid(1 << 21, &[64, too_large], 0),
        CircularBufferError::ClassTooLarge(too_large)
    );
    let too_many: Vec<usize> = (1..=MAX_CLASSES + 1).map(|i| i * 16).collect();
    assert_eq!(
        invalid(4096, &too_many, 0),
        CircularBufferError::TooManyClasses(MAX_CLASSES + 1)
    );
    assert!(matches!(
        invalid(1024, &[64, 64], 0),
        CircularBufferError::InvalidClasses(_)
    ));
    assert!(matches!(
        invalid(1024, &[128, 64], 0),
        CircularBufferError::InvalidClasses(_)
    ));
    assert!(matches!(
        invalid(1000, &[64], 0),
        CircularBufferError::InvalidCapacity(_)
    ));
    // Twice (largest + header) is 2 * 264 = 528 > 512.
    assert!(matches!(
        invalid(512, &[256], 0),
        CircularBufferError::InvalidCapacity(_)
    ));
    assert_eq!(
        invalid(1024, &[64], 101),
        CircularBufferError::InvalidPercent(101)
    );

    // The boundaries themselves are accepted.
    CircularBuffer::new(512, &[248], 100).unwrap();
    CircularBuffer::new(512, &[16], 0).unwrap();
    // `validate` allocates nothing, so huge capacities succeed immediately.
    CircularBuffer::validate(1 << 40, &[64, 4096], 10).unwrap();
}

#[test]
fn has_room_counts_the_filler() {
    let buffer = CircularBuffer::new(512, &[72, 200], 0).unwrap();
    let small: Vec<_> = (0..3)
        .map(|i| buffer.alloc(72, Kind::Mini, leaf(i)).unwrap())
        .collect();
    let large = buffer.alloc(200, Kind::Mini, leaf(3)).unwrap();
    let mut small = small.into_iter();
    buffer.free(small.next().unwrap());
    buffer.free(small.next().unwrap());

    // Head 160, tail 448: 224 bytes are free, enough for a 208-byte block,
    // but at offset 448 it would cross 512 and needs a 64-byte filler first.
    assert_eq!(buffer.used(), 288);
    assert!(!buffer.has_room(200));
    assert!(buffer.alloc(200, Kind::Mini, leaf(9)).is_none());
    assert_eq!(
        buffer.metrics().fillers,
        0,
        "a failed allocation adds no filler"
    );

    // A 72-byte block also needs the filler, and both fit.
    assert!(buffer.has_room(72));
    let c = buffer.alloc(72, Kind::Mini, leaf(4)).unwrap();
    assert_eq!(offset(&buffer, &c), 0);
    assert_eq!(buffer.metrics().fillers, 1);

    buffer.free(small.next().unwrap());
    buffer.free(large);
    buffer.free(c);
    assert_eq!(buffer.used(), 0);
    assert!(!buffer.has_room(512));
    assert!(!buffer.has_room(usize::MAX));
}

#[test]
fn in_second_chance_follows_tail_and_percent() {
    // 50 percent of 1024: blocks at least 512 bytes behind the tail.
    let buffer = CircularBuffer::new(1024, &[120], 50).unwrap();
    let blocks: Vec<_> = (0..6)
        .map(|i| buffer.alloc(120, Kind::Mini, leaf(i)).unwrap())
        .collect();
    // Tail 768: block 1 (addr 128) is 640 behind; block 4 (addr 512) is 256 behind.
    assert!(buffer.in_second_chance(blocks[1].addr()));
    assert!(!buffer.in_second_chance(blocks[4].addr()));
    blocks.into_iter().for_each(|block| buffer.free(block));

    // Percent 0 disables the region; percent 100 puts every block in it.
    for (percent, expected) in [(0, false), (100, true)] {
        let buffer = CircularBuffer::new(1024, &[64], percent).unwrap();
        let block = buffer.alloc(64, Kind::Mini, leaf(1)).unwrap();
        assert_eq!(buffer.in_second_chance(block.addr()), expected);
        buffer.free(block);
    }
}

#[test]
fn freeing_a_block_of_another_buffer_panics() {
    let a = CircularBuffer::new(512, &[64], 0).unwrap();
    let b = CircularBuffer::new(512, &[64], 0).unwrap();
    let block = a.alloc(64, Kind::Mini, leaf(1)).unwrap();

    let result = catch_unwind(AssertUnwindSafe(|| b.free(block)));
    assert!(result.is_err());
    // `b` is unchanged and still usable.
    assert_eq!(b.used(), 0);
    let other = b.alloc(64, Kind::Mini, leaf(2)).unwrap();
    b.free(other);
    // The block went into the panicking call, so `a` keeps it outstanding.
    keep_alive(a);
}

#[test]
fn retire_without_free_panics_and_changes_nothing() {
    let buffer = CircularBuffer::new(1024, &[64], 0).unwrap();
    let block = buffer.alloc(64, Kind::Mini, leaf(1)).unwrap();
    let Claim::Victim(v) = buffer.claim_victim() else {
        panic!("expected a victim");
    };

    let result = catch_unwind(AssertUnwindSafe(|| buffer.retire(v)));
    assert!(result.is_err());

    // The claim stands; the eviction can still finish properly.
    assert_eq!(buffer.used(), H + 64);
    buffer.free(block);
    buffer.retire(v);
    assert_eq!(buffer.used(), 0);
}

#[test]
#[should_panic(expected = "is not a class")]
fn a_size_that_is_not_a_class_panics() {
    let buffer = CircularBuffer::new(1024, &[64, 128], 0).unwrap();
    let _ = buffer.alloc(96, Kind::Mini, leaf(1));
}

#[test]
fn dropping_the_buffer_with_a_block_out_leaks_the_slab() {
    let buffer = CircularBuffer::new(512, &[64], 0).unwrap();
    let mut block = buffer.alloc(64, Kind::Mini, leaf(1)).unwrap();
    block.as_mut().fill(7);
    drop(buffer);

    // The bytes stay valid after the buffer is gone.
    assert!(block.as_ref().iter().all(|&byte| byte == 7));
    block.as_mut()[0] = 8;
    assert_eq!(block.as_ref()[0], 8);
    keep_alive(block);
}

#[test]
fn blocks_are_24_bytes_with_a_niche() {
    assert_eq!(size_of::<Block>(), 24);
    assert_eq!(size_of::<Option<Block>>(), 24);
}

#[test]
fn blocks_move_between_threads() {
    let buffer = CircularBuffer::new(1024, &[64], 0).unwrap();
    let mut block = buffer.alloc(64, Kind::Mini, leaf(1)).unwrap();
    let block = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                block.as_mut().fill(3);
                block
            })
            .join()
            .unwrap()
    });
    assert!(block.as_ref().iter().all(|&byte| byte == 3));
    buffer.free(block);
}
