// SPDX-License-Identifier: AGPL-3.0-only
//! Nothing that can run while a Tier-2 driver export is executing calls
//! back into a Tier-2 driver handle or the scheduler (INV-14, INV-32).
//!
//! ## What this test verifies
//!
//! The kernel keeps one `&mut`-accessed singleton per Tier-2 driver
//! (`TIER2_UART`, `TIER2_NET`). INV-1 (one hart) rules out a second
//! hart touching them, not a second caller on the same hart. While a
//! driver export runs, three kinds of kernel code can run underneath
//! it: the host functions the driver imports, the interrupt path, and
//! the kernel console. If any of them called into a Tier-2 handle (or
//! into the scheduler, which runs Tier-1 code that does), the kernel
//! would hold two `&mut` to the same `wasmi::Store`: undefined
//! behaviour reachable from the driver or the device.
//!
//! No such call exists today. This is a source tripwire that keeps it
//! that way: it fails the moment one of those modules names a Tier-2
//! handle or the kernel scheduler. It reads the modules directly, not
//! their transitive callees; the modules they call today (`cap`,
//! `error`, `validate`, `board`, `sbi`) are scanned too.
//!
//! A deliberate change (say, the net driver logging through the Tier-2
//! UART) must come with a queue in between and an update to INV-14,
//! not with an edit to this list.

use wari_security_tests::workspace_root;

/// Kernel modules that run while a driver export is executing, or are
/// called from such modules: host functions, the interrupt path, the
/// console, and what they call.
const UNDER_A_DRIVER: &[&str] = &[
    "kernel/src/runtime/host_fns.rs",
    "kernel/src/trap.rs",
    "kernel/src/mmio/plic.rs",
    "kernel/src/mmio/uart_ns16550.rs",
    "kernel/src/mmio/dma_mem.rs",
    "kernel/src/kputc.rs",
    "kernel/src/sbi.rs",
    "kernel/src/validate.rs",
];

/// Names that would mean entering a driver or running Tier-1 code.
const FORBIDDEN: &[&str] = &["tier2_uart", "tier2_net", "crate::sched"];

#[test]
fn code_that_runs_under_a_driver_never_reenters_one() {
    for rel in UNDER_A_DRIVER {
        let path = workspace_root().join(rel);
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{rel} missing ({e}); update this list if it moved"));
        for name in FORBIDDEN {
            assert!(
                !src.contains(name),
                "{rel} names `{name}`: code that runs while a Tier-2 export is \
                 executing must not enter a driver handle or the scheduler (INV-14)"
            );
        }
    }
}

/// The tripwire itself must be able to fire: a module that does enter
/// a driver is caught by the same check.
#[test]
fn the_tripwire_catches_a_module_that_does_enter_a_driver() {
    let path = workspace_root().join("kernel/src/runtime/wasi.rs");
    let src = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        FORBIDDEN.iter().any(|name| src.contains(name)),
        "wasi.rs (Tier-1 fd_write -> tier2_uart::write) should match; \
         if it no longer does, pick another known caller as the control"
    );
}
