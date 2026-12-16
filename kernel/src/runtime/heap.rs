// SPDX-License-Identifier: AGPL-3.0-only
//! Bump arena plus small-block pool backing the kernel's
//! `#[global_allocator]`.
//!
//! ## Why bump (Simplicity First)
//!
//! Phase 0b has exactly one consumer of the heap: wasmi's instantiation
//! machinery during `runtime::run_noop` at boot. There is no second
//! caller, no fragmentation pressure, no concurrent allocator user
//! (INV-1), and no need to free anything (the arena dies with the
//! kernel image at reset). A bump allocator is the smallest sound
//! implementation that satisfies `core::alloc::GlobalAlloc` for this
//! one shot.
//!
//! ## Why no-free (bump arena)
//!
//! Freeing a bump range is a no-op. Phase 0 is arena-per-boot — we
//! never reset and re-init. When a real allocator (free-list or buddy)
//! arrives for repeated WASM instance creation, the bump retires.
//!
//! ## Small-block pool (PM-115)
//!
//! wasmi boxes a host error each time a tenant blocks and frees it on
//! resume. On the bump alone every block leaked 176 B and a tenant
//! looping on IPC stopped the kernel. Requests of at most
//! [`BLOCK_BYTES`] now come from a static pool of equal blocks, and
//! only from it: a freed block is reused, and a full pool fails the
//! request instead of falling back to the bump. The bookkeeping is
//! pure and host-tested (`wari_mem::small_slab`); this file maps
//! indices to addresses. A host fn about to block checks
//! [`room_to_suspend`] first, so blocking never reaches a failed
//! allocation.
//!
//! ## Why hand-rolled vs `linked_list_allocator`
//!
//! The hand-rolled version is ~80 LOC with one `unsafe impl`, all
//! reviewable in one screen. Pulling `linked_list_allocator` (or
//! `talc`, `buddy_system_allocator`) imports an audited dep we don't
//! need yet — the Tier-0 trust base stays smaller. When Phase 1's
//! requirements force a real allocator, we revisit the dep choice
//! against the then-current needs.
//!
//! ## Invariants
//!
//! - INV-1 (single-hart): `HEAP_CURSOR` and `SMALL_INDEX` are mutated
//!   without a lock.
//! - INV-12: the arena `[HEAP_CURSOR, HEAP_END)` is set up once during
//!   `kvm::init` and never re-initialized; after init, only `alloc()`
//!   advances the cursor; `HEAP_CURSOR <= HEAP_END` always holds.
//!   Small requests are served by the pool only, and a pool block is
//!   handed out only while free.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, addr_of, addr_of_mut};

use wari_mem::small_slab::{block_index, fits, SlabIndex, BLOCK_BYTES};

/// Cursor — next free byte in the arena. Monotonic post-init.
static mut HEAP_CURSOR: usize = 0;

/// Exclusive upper bound of the arena.
static mut HEAP_END: usize = 0;

/// Bitmap words of the small-block pool: 64 words = 4096 blocks of
/// [`BLOCK_BYTES`] = 512 KiB of `.bss`.
const SMALL_WORDS: usize = 64;

/// Blocks in the small-block pool.
const SMALL_CAPACITY: usize = SlabIndex::<SMALL_WORDS>::CAPACITY;

/// One pool block, aligned to its own size so every request
/// [`fits`] accepts is aligned.
#[repr(C, align(128))]
struct Block([u8; BLOCK_BYTES]);

/// Backing memory of the small-block pool (PM-115). Static, so it is
/// reserved at link time and never comes out of the bump arena.
static mut SMALL_MEM: [Block; SMALL_CAPACITY] = [const { Block([0; BLOCK_BYTES]) }; SMALL_CAPACITY];

/// Which pool blocks are taken (pure bookkeeping, host-tested in
/// `wari_mem::small_slab`).
static mut SMALL_INDEX: SlabIndex<SMALL_WORDS> = SlabIndex::new();

/// Address of the first pool block.
fn small_base() -> usize {
    addr_of!(SMALL_MEM) as usize
}

/// Pool blocks one suspension takes at its peak: the host error wasmi
/// 0.32.3 boxes for the yield, and the wrapper it boxes around it and
/// frees at once (PM-115; both are 88 B).
const SUSPEND_BLOCKS: usize = 2;

/// `true` if the pool can take one more suspension. A host fn about to
/// block a tenant checks this first and answers `E_NOMEM` when it is
/// `false`: the tenant gets an error, and the kernel never reaches an
/// allocation failure it cannot return (R2, R5).
pub fn room_to_suspend() -> bool {
    // SAFETY: INV-1 single-hart, INV-12; a read of the count, no
    // reference to the static outlives the call.
    let free = unsafe { (*addr_of!(SMALL_INDEX)).free_blocks() };
    free >= SUSPEND_BLOCKS
}

/// Small-block pool blocks currently taken, out of its capacity.
pub fn small_blocks_in_use() -> (usize, usize) {
    // SAFETY: INV-1 single-hart, INV-12; a read of the count, no
    // reference to the static outlives the call.
    let used = unsafe { (*addr_of!(SMALL_INDEX)).in_use() };
    (used, SMALL_CAPACITY)
}

/// Diagnostic accessor — returns (cursor, end). Used for debug
/// kprintlns; safe under INV-1.
pub fn diagnostic_state() -> (usize, usize) {
    // SAFETY: INV-1 single-hart, reads only.
    unsafe {
        let c = core::ptr::read_volatile(core::ptr::addr_of!(HEAP_CURSOR));
        let e = core::ptr::read_volatile(core::ptr::addr_of!(HEAP_END));
        (c, e)
    }
}

/// Bump allocator type — zero-sized; all state lives in the static
/// pair above. One instance, registered as `#[global_allocator]`.
pub struct BumpAllocator;

#[global_allocator]
static ALLOCATOR: BumpAllocator = BumpAllocator;

/// Initialize the global heap arena.
///
/// # Preconditions
/// - Called exactly once during boot (`mem::kvm::init`).
/// - `start <= end`, both word-aligned.
/// - The range `[start, end)` is identity-mapped kernel-writable RAM.
/// - No prior `alloc` has executed (no allocator users before init).
///
/// # Postconditions
/// - `HEAP_CURSOR == start`, `HEAP_END == end`. INV-12 established.
///
/// # Safety
///
/// Caller asserts the preconditions above. Violating them (calling
/// twice, racing with an allocation, passing an invalid range) breaks
/// INV-12 and any subsequent `alloc` is undefined behavior.
pub unsafe fn init(start: usize, end: usize) {
    debug_assert!(start <= end);
    // SAFETY: INV-1 (single-hart), INV-12 (one-time init pre-allocator-
    // use). Caller guarantees no concurrent or prior allocator activity.
    unsafe {
        HEAP_CURSOR = start;
        HEAP_END = end;
    }
}

// SAFETY: INV-1 + INV-12. Single-hart kernel; the cursor and the pool
// index are mutated only by `alloc()`/`dealloc()`, so concurrent access
// is structurally absent. The arena bounds are established once at boot
// via `init()` and never re-initialized; a pool block is handed out only
// while free and is never also a bump range (INV-12).
unsafe impl GlobalAlloc for BumpAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // Small requests come from the pool and only from it: a full
        // pool is an allocation failure, not a fall-back to the bump,
        // so a request that is freed can never leak (INV-12).
        if fits(layout.size(), layout.align()) {
            // SAFETY: INV-1 + INV-12. Single-hart; the index is only
            // reached through this raw pointer for the call.
            let taken = unsafe { (*addr_of_mut!(SMALL_INDEX)).alloc() };
            return match taken {
                Some(i) => (small_base() + i * BLOCK_BYTES) as *mut u8,
                None => ptr::null_mut(),
            };
        }
        // SAFETY: INV-1 + INV-12. Single-hart, post-init access to the
        // monotonic cursor. We compute a candidate aligned start, check
        // bounds, and either advance the cursor or return null.
        unsafe {
            let cursor = HEAP_CURSOR;
            let end = HEAP_END;

            let align = layout.align();
            let size = layout.size();

            // Round cursor up to the requested alignment. `align` is a
            // power of two by `Layout` invariant.
            let aligned = (cursor + align - 1) & !(align - 1);

            // Overflow / OOM check: if `aligned + size` would wrap, or
            // exceed `end`, we cannot satisfy this request.
            let new_cursor = match aligned.checked_add(size) {
                Some(v) => v,
                None => return ptr::null_mut(),
            };
            if new_cursor > end {
                return ptr::null_mut();
            }

            HEAP_CURSOR = new_cursor;
            aligned as *mut u8
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        // A pool block goes back to the pool. Anything else came from
        // the bump arena, which never frees (module docstring).
        if let Some(i) = block_index(small_base(), ptr as usize, SMALL_CAPACITY) {
            // SAFETY: INV-1 + INV-12. Single-hart; the index is only
            // reached through this raw pointer for the call. `free`
            // refuses an index that is not taken, so a stray pointer
            // cannot free a block twice; it is ignored.
            let _ = unsafe { (*addr_of_mut!(SMALL_INDEX)).free(i) };
        }
    }
}
