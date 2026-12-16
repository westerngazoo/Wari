// SPDX-License-Identifier: AGPL-3.0-only
//! Host pin: what wasmi 0.32.3 allocates each time a host fn suspends
//! a tenant (PM-115).
//!
//! The kernel blocks a tenant by returning a host error from the host
//! fn and resuming the parked invocation later (`runtime::tier1_pool`).
//! wasmi boxes that error and boxes a wrapper around it: two 88-byte
//! allocations per block. The wrapper is freed before control returns
//! to the kernel, the error when the invocation resumes. The kernel's
//! small-block pool (`wari_mem::small_slab`, 128-byte blocks) and its
//! `SUSPEND_BLOCKS = 2` reserve are sized from exactly this; if a
//! wasmi upgrade changes it, this test fails before the kernel does.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use wasmi::{Caller, Engine, Error, Linker, Module, ResumableCall, Store, Val};

/// Counts allocations and frees made by this thread while armed.
struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static FREES: AtomicUsize = AtomicUsize::new(0);
/// Largest single allocation seen while armed.
static LARGEST: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards every call to `System` unchanged; the counters are
// atomics and the armed flag is a const-initialized thread local, so
// counting never allocates or re-enters the allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ARMED.with(Cell::get) {
            FREES.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The host error the test's host fn yields with, like the kernel's
/// `IpcBlock`.
#[derive(Debug)]
struct Block;

impl core::fmt::Display for Block {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("block")
    }
}

impl wasmi::core::HostError for Block {}

/// `(module (import "env" "block" (func (result i32)))
///  (func (export "_start") call 0 drop call 0 drop))`
/// hand-assembled, so the test needs no WAT parser.
const MODULE: &[u8] = &[
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic, version
    0x01, 0x08, 0x02, 0x60, 0x00, 0x01, 0x7f, 0x60, 0x00, 0x00, // types
    0x02, 0x0d, 0x01, 0x03, b'e', b'n', b'v', 0x05, b'b', b'l', b'o', b'c', b'k', 0x00,
    0x00, // import env.block: type 0
    0x03, 0x02, 0x01, 0x01, // func 1: type 1
    0x07, 0x0a, 0x01, 0x06, b'_', b's', b't', b'a', b'r', b't', 0x00, 0x01, // export
    0x0a, 0x0a, 0x01, 0x08, 0x00, 0x10, 0x00, 0x1a, 0x10, 0x00, 0x1a, 0x0b, // code
];

/// Allocations, frees and largest allocation made while `f` runs.
fn measure<T>(f: impl FnOnce() -> T) -> (T, usize, usize, usize) {
    ALLOCS.store(0, Ordering::Relaxed);
    FREES.store(0, Ordering::Relaxed);
    LARGEST.store(0, Ordering::Relaxed);
    ARMED.with(|a| a.set(true));
    let out = f();
    ARMED.with(|a| a.set(false));
    (
        out,
        ALLOCS.load(Ordering::Relaxed),
        FREES.load(Ordering::Relaxed),
        LARGEST.load(Ordering::Relaxed),
    )
}

#[test]
fn each_block_boxes_two_88_byte_errors_and_resume_frees_both() {
    let engine = Engine::default();
    let module = Module::new(&engine, MODULE).expect("hand-assembled module is valid");
    let mut store = Store::new(&engine, ());
    let mut linker = <Linker<()>>::new(&engine);
    linker
        .func_wrap("env", "block", |_: Caller<'_, ()>| -> Result<i32, Error> {
            Err(Error::host(Block))
        })
        .expect("one import");
    let instance = linker
        .instantiate(&mut store, &module)
        .and_then(|p| p.start(&mut store))
        .expect("instantiates");
    let start = instance.get_func(&store, "_start").expect("exports _start");

    // First block: also warms up wasmi's per-call state; not measured.
    let first = start
        .call_resumable(&mut store, &[], &mut [])
        .expect("yields");
    let ResumableCall::Resumable(first) = first else {
        panic!("the host error must suspend, not finish");
    };
    assert!(first.host_error().downcast_ref::<Block>().is_some());

    // Second block, measured: resume out of the first, into the second.
    let (second, allocs, frees, largest) =
        measure(|| first.resume(&mut store, &[Val::I32(0)], &mut []));
    let Ok(ResumableCall::Resumable(second)) = second else {
        panic!("the second call must suspend too");
    };
    // The block boxes two errors and frees the wrapper at once; the
    // first block's error goes with the resume. Net: one new box.
    assert_eq!(allocs, 2, "allocations per block");
    assert_eq!(largest, 88, "bytes per allocation");
    assert_eq!(frees, 2, "frees: the wrapper and the previous error");

    // Resuming out of the last block frees its error. Finishing the
    // call allocates one 256-byte buffer: once per finished call, not
    // per block, and above the pool's block size, so it is not part of
    // what PM-115 bounds. Pinned so a change shows up here.
    let (done, allocs, frees, largest) =
        measure(|| second.resume(&mut store, &[Val::I32(0)], &mut []));
    assert!(matches!(done, Ok(ResumableCall::Finished)));
    assert_eq!(frees, 1, "resume frees the parked error");
    assert_eq!((allocs, largest), (1, 256), "finishing the call");
}
