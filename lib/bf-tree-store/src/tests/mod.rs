use super::*;

mod superblock;

pub(super) fn superblock(page_size: usize) -> Superblock {
    Superblock {
        page_size,
        inner_capacity: 128,
        max_key_len: 8,
        max_value_len: 16,
    }
}
