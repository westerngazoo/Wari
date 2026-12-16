// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial: blocking on IPC costs the kernel heap nothing
//! (PM-115, INV-12).
//!
//! wasmi boxes a host error every time a tenant blocks and frees it on
//! resume. The kernel heap used to be a bump arena that never took
//! memory back, so each block leaked 176 B and a tenant looping on IPC
//! stopped the whole kernel after ~9 400 blocks (QEMU). Small requests
//! now come from a fixed pool that reuses freed blocks.
//!
//! `apps/ipcflood` runs a client and a server that make 60 000 round
//! trips, over 120 000 blocks, at every boot; the kernel reports its
//! heap cursor every 10 000 blocks. The cursor must not move between
//! reports, and both instances must finish.

use std::time::Duration;

use wari_security_tests::{boot_kernel_capture_with_net, markers};

/// The flood ends a few seconds into boot on QEMU TCG; the budget
/// covers a slow host.
const WALLCLOCK: Duration = Duration::from_secs(40);

/// Reports a 120 000-block flood produces at one per 10 000 blocks,
/// leaving out the blocks other tenants add.
const MIN_REPORTS: usize = 12;

/// The `cursor=0x…` value of each heap report, in order.
fn cursors(text: &str) -> Vec<u64> {
    text.lines()
        .filter(|l| l.contains(markers::HEAP_REPORT))
        .filter_map(|l| {
            let hex = l.split("cursor=0x").nth(1)?.split_whitespace().next()?;
            u64::from_str_radix(hex, 16).ok()
        })
        .collect()
}

#[test]
fn ipc_blocks_leave_the_kernel_heap_flat() {
    let text = boot_kernel_capture_with_net(WALLCLOCK);
    let reports = cursors(&text);
    assert!(
        reports.len() >= MIN_REPORTS,
        "{} heap reports, want at least {MIN_REPORTS}: the flood did not run to the end:\n{text}",
        reports.len()
    );
    assert!(
        reports.windows(2).all(|w| w[0] == w[1]),
        "the heap cursor moved while tenants only blocked on IPC: {reports:#x?}"
    );
    assert_eq!(
        text.matches(markers::IPCFLOOD_DONE).count(),
        2,
        "client and server must both finish the flood:\n{text}"
    );
    assert!(!text.contains(markers::IPCFLOOD_FAILED), "{text}");
    for needle in ["panicked at", "[trap] exception"] {
        assert!(!text.contains(needle), "kernel failure `{needle}`:\n{text}");
    }
}

#[test]
fn cursors_reads_every_report() {
    let text = "[heap] ipc blocks=10000 cursor=0x81432a40 end=0x815e1000 small=279/4096\n\
                noise\n\
                [heap] ipc blocks=20000 cursor=0x81432a41 end=0x815e1000 small=279/4096\n";
    assert_eq!(cursors(text), vec![0x8143_2a40, 0x8143_2a41]);
    assert!(cursors("[heap] ipc blocks=1 cursor=zz").is_empty());
}
