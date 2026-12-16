// SPDX-License-Identifier: AGPL-3.0-only
//! Bookkeeping for a fixed pool of equal-size small blocks (pure).
//!
//! The kernel heap (`kernel/src/runtime/heap.rs`) is a bump arena that
//! never takes memory back. wasmi boxes a host error on every IPC block
//! and frees it on resume (PM-115), so with the bump alone every block
//! leaked 176 B until the kernel ran out of heap. Small requests
//! (at most [`BLOCK_BYTES`]) are therefore served from a static pool of
//! equal blocks reserved at boot, and a freed block goes back to the
//! pool. This module is the pool's bookkeeping: which block indices are
//! taken. It holds no memory and no pointers; the kernel maps an index
//! to an address and back with [`block_index`].
//!
//! Prior art: the fixed-size "slab" of Bonwick's allocator (USENIX
//! Summer '94) reduced to a single size class, and the bitmap free
//! tracking already used by [`crate::page_alloc`].
//!
//! ## Invariants
//!
//! - `in_use` equals the number of set bits in `used`.
//! - A block index is handed out by [`SlabIndex::alloc`] only while its
//!   bit is clear, and [`SlabIndex::free`] only clears a set bit, so no
//!   index is ever out twice.

/// Size and alignment of every block. Covers the 88-byte `ErrorKind`
/// boxes wasmi 0.32.3 allocates per IPC block with room to spare.
pub const BLOCK_BYTES: usize = 128;

/// Bits per bitmap word.
const WORD_BITS: usize = u64::BITS as usize;

/// Why [`SlabIndex::free`] refused an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlabError {
    /// The index is not below the pool's capacity.
    OutOfRange,
    /// The block is not taken: a double free, or a free of a block
    /// never handed out.
    NotAllocated,
}

/// `true` if a request of `size` bytes aligned to `align` is served by
/// a block: it fits in one and the block's alignment satisfies it.
///
/// ```
/// use wari_mem::small_slab::{fits, BLOCK_BYTES};
/// assert!(fits(88, 8));
/// assert!(fits(BLOCK_BYTES, BLOCK_BYTES));
/// assert!(!fits(BLOCK_BYTES + 1, 8)); // too big: the bump serves it
/// assert!(!fits(16, 4096));           // alignment the blocks lack
/// ```
pub const fn fits(size: usize, align: usize) -> bool {
    size <= BLOCK_BYTES && align <= BLOCK_BYTES
}

/// The block index of `addr` in a pool of `capacity` blocks starting at
/// `base`, or `None` if `addr` is not the start of one of its blocks.
///
/// The kernel uses `None` to tell a bump allocation from a pool one.
///
/// ```
/// use wari_mem::small_slab::{block_index, BLOCK_BYTES};
/// let base = 0x8000_0000;
/// assert_eq!(block_index(base, base + 2 * BLOCK_BYTES, 4), Some(2));
/// assert_eq!(block_index(base, base + 4 * BLOCK_BYTES, 4), None); // past the end
/// assert_eq!(block_index(base, base + 1, 4), None);               // not a block start
/// assert_eq!(block_index(base, base - BLOCK_BYTES, 4), None);     // below the pool
/// ```
pub const fn block_index(base: usize, addr: usize, capacity: usize) -> Option<usize> {
    if addr < base {
        return None;
    }
    let offset = addr - base;
    if !offset.is_multiple_of(BLOCK_BYTES) {
        return None;
    }
    let index = offset / BLOCK_BYTES;
    if index < capacity {
        Some(index)
    } else {
        None
    }
}

/// Which blocks of a pool of `WORDS * 64` blocks are taken.
pub struct SlabIndex<const WORDS: usize> {
    /// Bit `i` set ⇔ block `i` is taken.
    used: [u64; WORDS],
    /// Number of set bits in `used`.
    in_use: usize,
}

impl<const WORDS: usize> SlabIndex<WORDS> {
    /// Number of blocks the pool tracks.
    pub const CAPACITY: usize = WORDS * WORD_BITS;

    /// An index with every block free. `const` so it can initialize a
    /// `static`.
    pub const fn new() -> Self {
        Self {
            used: [0; WORDS],
            in_use: 0,
        }
    }

    /// Take the lowest free block.
    ///
    /// # Contract
    /// - Returns `Some(i)` with `i < CAPACITY` and block `i` now taken,
    ///   or `None` (nothing changed) when every block is taken.
    /// - Never panics.
    pub fn alloc(&mut self) -> Option<usize> {
        for (w, word) in self.used.iter_mut().enumerate() {
            if *word != u64::MAX {
                let bit = word.trailing_ones() as usize;
                *word |= 1 << bit;
                self.in_use += 1;
                return Some(w * WORD_BITS + bit);
            }
        }
        None
    }

    /// Give block `index` back.
    ///
    /// # Contract
    /// - On `Ok`, block `index` is free again.
    /// - Errors, with nothing changed: [`SlabError::OutOfRange`] if
    ///   `index >= CAPACITY`, [`SlabError::NotAllocated`] if the block
    ///   is not taken.
    /// - Never panics.
    pub fn free(&mut self, index: usize) -> Result<(), SlabError> {
        let word = self
            .used
            .get_mut(index / WORD_BITS)
            .ok_or(SlabError::OutOfRange)?;
        let mask = 1u64 << (index % WORD_BITS);
        if *word & mask == 0 {
            return Err(SlabError::NotAllocated);
        }
        *word &= !mask;
        self.in_use -= 1;
        Ok(())
    }

    /// Number of blocks taken.
    pub const fn in_use(&self) -> usize {
        self.in_use
    }

    /// `true` if at least `blocks` blocks are free: that many
    /// [`alloc`](Self::alloc) calls in a row will succeed.
    ///
    /// ```
    /// use wari_mem::small_slab::SlabIndex;
    /// let mut s = SlabIndex::<1>::new();
    /// for _ in 0..62 {
    ///     s.alloc();
    /// }
    /// assert!(s.has_room(2));  // exactly two left
    /// s.alloc();
    /// assert!(!s.has_room(2)); // one left: refused
    /// ```
    pub const fn has_room(&self, blocks: usize) -> bool {
        Self::CAPACITY - self.in_use >= blocks
    }
}

impl<const WORDS: usize> Default for SlabIndex<WORDS> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Two = SlabIndex<2>;

    #[test]
    fn alloc_hands_out_every_block_once_then_refuses() {
        let mut s = Two::new();
        for i in 0..Two::CAPACITY {
            assert_eq!(s.alloc(), Some(i));
        }
        assert_eq!(s.in_use(), Two::CAPACITY);
        assert!(s.has_room(0));
        assert!(!s.has_room(1));
        assert_eq!(s.alloc(), None);
        assert_eq!(s.in_use(), Two::CAPACITY);
    }

    #[test]
    fn has_room_draws_the_line_at_the_exact_count() {
        let mut s = Two::new();
        assert!(s.has_room(Two::CAPACITY));
        assert!(!s.has_room(Two::CAPACITY + 1));
        for _ in 0..Two::CAPACITY - 2 {
            s.alloc();
        }
        assert!(s.has_room(2));
        let i = s.alloc().unwrap_or(usize::MAX);
        assert!(!s.has_room(2));
        assert!(s.has_room(1));
        assert_eq!(s.free(i), Ok(()));
        assert!(s.has_room(2));
    }

    #[test]
    fn a_freed_block_is_reused() {
        let mut s = Two::new();
        for _ in 0..Two::CAPACITY {
            s.alloc();
        }
        assert_eq!(s.free(70), Ok(()));
        assert_eq!(s.in_use(), Two::CAPACITY - 1);
        assert_eq!(s.alloc(), Some(70));
    }

    /// PM-115's pattern: two boxes per IPC block, freed on resume.
    /// Any number of rounds uses the same two blocks.
    #[test]
    fn alloc_free_churn_stays_flat() {
        let mut s = Two::new();
        for _ in 0..100_000 {
            let a = s.alloc();
            let b = s.alloc();
            assert_eq!((a, b), (Some(0), Some(1)));
            assert_eq!(s.free(1), Ok(()));
            assert_eq!(s.free(0), Ok(()));
        }
        assert_eq!(s.in_use(), 0);
    }

    #[test]
    fn double_free_is_refused_and_changes_nothing() {
        let mut s = Two::new();
        let i = s.alloc().unwrap_or(usize::MAX);
        assert_eq!(s.free(i), Ok(()));
        assert_eq!(s.free(i), Err(SlabError::NotAllocated));
        assert_eq!(s.in_use(), 0);
        // The block is still handed out exactly once.
        assert_eq!(s.alloc(), Some(i));
        assert_eq!(s.alloc(), Some(i + 1));
    }

    #[test]
    fn free_of_a_never_allocated_block_is_refused() {
        let mut s = Two::new();
        assert_eq!(s.free(3), Err(SlabError::NotAllocated));
        assert_eq!(s.in_use(), 0);
    }

    #[test]
    fn free_out_of_range_is_refused() {
        let mut s = Two::new();
        assert_eq!(s.free(Two::CAPACITY), Err(SlabError::OutOfRange));
        assert_eq!(s.free(usize::MAX), Err(SlabError::OutOfRange));
    }

    #[test]
    fn fits_draws_the_line_at_one_block() {
        assert!(fits(1, 1));
        assert!(fits(0, 1));
        assert!(fits(BLOCK_BYTES, BLOCK_BYTES));
        assert!(!fits(BLOCK_BYTES + 1, 1));
        assert!(!fits(8, BLOCK_BYTES * 2));
    }

    #[test]
    fn block_index_round_trips_every_block() {
        let base = 0x1000;
        for i in 0..Two::CAPACITY {
            assert_eq!(
                block_index(base, base + i * BLOCK_BYTES, Two::CAPACITY),
                Some(i)
            );
        }
        assert_eq!(
            block_index(base, base + Two::CAPACITY * BLOCK_BYTES, Two::CAPACITY),
            None
        );
        assert_eq!(
            block_index(base, base + BLOCK_BYTES / 2, Two::CAPACITY),
            None
        );
        assert_eq!(block_index(base, 0, Two::CAPACITY), None);
    }
}
