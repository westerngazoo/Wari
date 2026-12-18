// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial: a Tier-1 that recurses until the engine stops it is
//! faulted; the kernel survives, and what it cost the kernel heap is
//! bounded.
//!
//! ## What this test verifies
//!
//! Two tenants run [`recursion_bomb`]: one self-calling function with
//! 500 locals, 66 bytes of wasm in all. wasmi traps each and the
//! kernel reports a runtime trap for both (that the trap is
//! `StackOverflow` is pinned on the host, in `wasmi_stack_growth.rs`),
//! so the attack is contained in the sense the other tests in this
//! directory mean: no panic, the scheduler runs out of tenants and the
//! kernel idles. Both slots run the attack, so the only peer shown to
//! survive a bomb is the second bomb; a well-behaved tenant next to
//! one is not part of this test.
//!
//! The second assertion is about the price. wasmi grows its value
//! stack on the kernel heap on the way to the trap
//! (`wasmi_stack_growth.rs` pins how much on the host), and the
//! kernel heap does not take blocks of that size back. The test reads
//! the heap cursor before and after the probes and compares it with a
//! control run of a module that does nothing. Today a bomb costs
//! about 4 MiB that the kernel never recovers: that is a defect,
//! tracked as PM-123. [`MAX_COST_PER_BOMB`] pins it as a ceiling so it
//! cannot get worse unnoticed; the fix for PM-123 lowers the ceiling
//! to what a tenant is allowed to cost.
//!
//! Attack class: resource exhaustion through the interpreter's own
//! bookkeeping (Stack Clash, CVE-2017-1000364; Wasmtime
//! GHSA-fc7q-w4mv-833p).

use std::time::Duration;

use wari_security_tests::{boot_probe_kernel, markers, recursion_bomb, DEFAULT_WALLCLOCK};

/// Budget for one boot. The probe kernel runs no demo and no network
/// wait, so the default is ample.
const WALLCLOCK: Duration = DEFAULT_WALLCLOCK;

/// Tenants that run the probe (the two demo slots).
const PROBES: u64 = 2;

/// Kernel heap one bomb may cost beyond what an idle module costs.
/// Measured: 4 158 632 bytes requested by wasmi on the host, a little
/// more on the heap once alignment is counted.
const MAX_COST_PER_BOMB: u64 = 4_300_000;

/// A cost under this means the bomb never reached wasmi's stack (the
/// probe did not run, or the engine's limits changed): the ceiling
/// above would then pass without testing anything.
const MIN_COST_PER_BOMB: u64 = 64 * 1024;

/// `(module (func (export "_start")))`: the control.
const IDLE: &[u8] = &[
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic, version
    0x01, 0x04, 0x01, 0x60, 0x00, 0x00, // type: () -> ()
    0x03, 0x02, 0x01, 0x00, // one function
    0x07, 0x0a, 0x01, 0x06, b'_', b's', b't', b'a', b'r', b't', 0x00, 0x00, // export
    0x0a, 0x04, 0x01, 0x02, 0x00, 0x0b, // empty body
];

/// Heap the probes took, from the two cursor lines of a probe kernel.
fn heap_taken(text: &str) -> u64 {
    let before = markers::heap_cursor(text, markers::HEAP_BEFORE_PROBES);
    let after = markers::heap_cursor(text, markers::HEAP_AFTER_PROBES);
    match (before, after) {
        (Some(before), Some(after)) if after >= before => after - before,
        _ => panic!("no usable heap cursor lines; did the scheduler return?\n{text}"),
    }
}

#[test]
fn a_recursion_bomb_is_faulted_and_its_heap_cost_is_bounded() {
    let idle = boot_probe_kernel("idle", IDLE, WALLCLOCK);
    assert!(
        markers::tier1_event(&idle, markers::T1_RETURNED),
        "control probe did not run:\n{idle}",
    );
    let idle_taken = heap_taken(&idle);

    let text = boot_probe_kernel("recursion-bomb", &recursion_bomb(500, 2_000), WALLCLOCK);
    assert!(
        text.contains(markers::BOOT_BANNER),
        "kernel did not boot:\n{text}",
    );

    // Containment: both tenants are trapped, the kernel carries on.
    assert_eq!(
        text.matches(markers::T1_TRAP).count() as u64,
        PROBES,
        "each bomb must end in a runtime trap:\n{text}",
    );
    assert!(!text.contains("panicked at"), "rust panic:\n{text}");

    // The price.
    let taken = heap_taken(&text);
    let per_bomb = taken
        .checked_sub(idle_taken)
        .unwrap_or_else(|| panic!("bombs took {taken} B, an idle module {idle_taken} B"))
        / PROBES;
    assert!(
        per_bomb >= MIN_COST_PER_BOMB,
        "a bomb cost {per_bomb} B: it never reached the engine's stack",
    );
    assert!(
        per_bomb <= MAX_COST_PER_BOMB,
        "a bomb cost the kernel heap {per_bomb} B, above the pinned ceiling",
    );
}
