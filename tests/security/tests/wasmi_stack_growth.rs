// SPDX-License-Identifier: AGPL-3.0-only
//! Host pin: what a deep recursion makes wasmi 0.32.3 ask the
//! allocator for under the kernel's Tier-1 engine configuration.
//!
//! ## What this test verifies
//!
//! The kernel builds every Tier-1 engine from `Config::default()` plus
//! fuel metering (`kernel/src/runtime/loader.rs::load_tier1`), so
//! wasmi's default stack limits apply. A 66-byte module — one function
//! with 500 `i64` locals that calls itself — grows wasmi's value stack
//! until wasmi traps it with `StackOverflow`. The trap is the
//! containment and this test checks it. It also pins the price: on
//! the way there wasmi requests about 4 MiB in allocations larger
//! than the kernel's 128-byte pool block, for under 20 000 units of
//! fuel (a step's budget is `wari_sched::TIER1_FUEL_PER_STEP`,
//! 10 000 000). The kernel heap serves requests of that size from an
//! arena that takes nothing back, so that memory is the tenant's to
//! spend and nobody's to recover.
//!
//! Attack class: resource exhaustion through the interpreter's own
//! bookkeeping (Stack Clash, CVE-2017-1000364, is the Linux instance;
//! the Wasmtime fuel bypass GHSA-fc7q-w4mv-833p the runtime one).
//!
//! This is a measurement of the engine, not of the kernel: it fails
//! when a wasmi upgrade or a change of limits moves the numbers, so
//! whoever changes either re-derives the kernel-side bound.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use wasmi::core::TrapCode;
use wasmi::{Config, Engine, Linker, Module, Store};

/// Requests up to this size come from the kernel's small-block pool
/// and are returned to it (`wari_mem::small_slab`); larger ones are
/// what this test counts.
const POOL_BLOCK_BYTES: usize = 128;

/// One scheduler step's fuel (`wari_sched::TIER1_FUEL_PER_STEP`).
const FUEL_PER_STEP: u64 = 10_000_000;

/// Locals in the recursive function. 500 was the worst case of a
/// sweep from 0 to 30 000 (wasmi rejects 49 999 at translation).
const LOCALS: u32 = 500;

/// Requested recursion depth; wasmi's default limit is 1 024 frames.
const DEPTH: i32 = 2_000;

/// Counts the bytes requested above [`POOL_BLOCK_BYTES`] by this
/// thread while armed. Same device as `wasmi_block_alloc.rs`; each
/// integration test is its own binary with its own global allocator,
/// so the two cannot share it.
struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

static LARGE_BYTES: AtomicUsize = AtomicUsize::new(0);
static LARGEST: AtomicUsize = AtomicUsize::new(0);

fn count(size: usize) {
    if size > POOL_BLOCK_BYTES && ARMED.with(Cell::get) {
        LARGE_BYTES.fetch_add(size, Ordering::Relaxed);
        LARGEST.fetch_max(size, Ordering::Relaxed);
    }
}

// SAFETY: forwards every call to `System` unchanged; the counters are
// atomics and the armed flag is a const-initialized thread local, so
// counting never allocates or re-enters the allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    // The kernel heap has no `realloc` of its own, so a grown buffer
    // is a fresh request for the whole new size there; count it so.
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Unsigned LEB128.
fn leb(mut v: u32, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Signed LEB128.
fn sleb(mut v: i32, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        let sign_clear = byte & 0x40 == 0;
        if (v == 0 && sign_clear) || (v == -1 && !sign_clear) {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Hand-assembled, so the test needs no WAT parser:
///
/// ```wat
/// (module
///   (func $f (param i32) (local i64 × locals)
///     (if (i32.eqz (local.get 0)) (then return))
///     (call $f (i32.sub (local.get 0) (i32.const 1))))
///   (func (export "_start") (call $f (i32.const depth))))
/// ```
fn recursion_bomb(locals: u32, depth: i32) -> Vec<u8> {
    let mut f = vec![0x01]; // one group of locals
    leb(locals, &mut f);
    f.extend([
        0x7e, // i64
        0x20, 0x00, 0x45, 0x04, 0x40, 0x0f, 0x0b, // if (local 0 == 0) return
        0x20, 0x00, 0x41, 0x01, 0x6b, 0x10, 0x00, 0x0b, // call f(local 0 - 1)
    ]);
    let mut start = vec![0x00, 0x41]; // no locals; i32.const
    sleb(depth, &mut start);
    start.extend([0x10, 0x00, 0x0b]); // call f

    let mut code = vec![0x02];
    for body in [&f, &start] {
        leb(body.len() as u32, &mut code);
        code.extend(body);
    }
    let mut module = vec![
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic, version
        0x01, 0x08, 0x02, 0x60, 0x01, 0x7f, 0x00, 0x60, 0x00, 0x00, // types
        0x03, 0x03, 0x02, 0x00, 0x01, // funcs
        0x07, 0x0a, 0x01, 0x06, b'_', b's', b't', b'a', b'r', b't', 0x00, 0x01, // export
        0x0a, // code section
    ];
    leb(code.len() as u32, &mut module);
    module.extend(code);
    module
}

#[test]
fn a_recursion_bomb_is_trapped_but_first_takes_megabytes_for_little_fuel() {
    // The kernel's Tier-1 configuration (`loader::load_tier1`).
    let mut config = Config::default();
    config.consume_fuel(true);
    let engine = Engine::new(&config);

    let bytes = recursion_bomb(LOCALS, DEPTH);
    assert_eq!(bytes.len(), 66, "the whole attack");
    let module = Module::new(&engine, &bytes[..]).expect("the bomb is valid wasm");
    let mut store = Store::new(&engine, ());
    store.set_fuel(FUEL_PER_STEP).expect("fuel metering is on");
    let instance = <Linker<()>>::new(&engine)
        .instantiate(&mut store, &module)
        .and_then(|pre| pre.start(&mut store))
        .expect("instantiates");
    let start = instance.get_func(&store, "_start").expect("exports _start");

    LARGE_BYTES.store(0, Ordering::Relaxed);
    LARGEST.store(0, Ordering::Relaxed);
    ARMED.with(|a| a.set(true));
    let outcome = start.call(&mut store, &[], &mut []);
    ARMED.with(|a| a.set(false));

    // Containment: wasmi stops the recursion itself.
    let err = outcome.expect_err("the recursion cannot finish");
    assert_eq!(
        err.as_trap_code(),
        Some(TrapCode::StackOverflow),
        "trapped by wasmi's stack limit, not by fuel: {err}",
    );

    // The price, pinned. Fuel is no brake here: the whole climb costs
    // a five-hundredth of one step.
    let fuel_used = FUEL_PER_STEP - store.get_fuel().expect("fuel metering is on");
    assert!(fuel_used < 20_000, "fuel used: {fuel_used}");
    assert_eq!(
        LARGE_BYTES.load(Ordering::Relaxed),
        4_158_632,
        "bytes requested above the pool block size",
    );
    assert_eq!(
        LARGEST.load(Ordering::Relaxed),
        2_060_288,
        "largest single request",
    );
}
