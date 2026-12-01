// SPDX-License-Identifier: AGPL-3.0-only
//! Nothing that can run while a Tier-2 driver export is executing
//! enters a Tier-2 driver handle or the scheduler (INV-14, INV-32).
//!
//! ## What this test verifies
//!
//! The kernel keeps one `&mut`-accessed singleton per Tier-2 driver
//! (`TIER2_UART`, `TIER2_NET`). INV-1 (one hart) rules out a second
//! hart touching them, not a second caller on the same hart. While a
//! driver export runs, three kinds of kernel code can run underneath
//! it: the host functions the driver imports (and the `cap` code they
//! call), the interrupt path, and the kernel console. If any of them
//! entered a Tier-2 handle (or the scheduler, which runs Tier-1 code
//! that does), the kernel could hold two `&mut` to the same
//! `wasmi::Store`: undefined behaviour reachable from a driver or a
//! device.
//!
//! This is a source tripwire with three checks:
//!
//! 1. The modules that run under a driver export do not name a Tier-2
//!    handle or the kernel scheduler at all.
//! 2. `cap/syscall.rs` is the one exception, because it also serves
//!    Tier-1 (socket syscalls). Its only path a driver can reach is the
//!    INV-26 drain behind `cap_revoke`/`cap_delete`, and that drain must
//!    keep returning early when the caller is a Tier-2 driver.
//! 3. No Tier-2 linker is given a Tier-1 socket import (`net_socket_*`),
//!    which would hand a driver a direct path into `tier2_net`.
//!
//! A deliberate change (say, the net driver logging through the Tier-2
//! UART) must come with a queue in between and an update to INV-14,
//! not with an edit to these lists.

use std::path::Path;

use wari_security_tests::workspace_root;

/// Single files that run under a driver export, or are called from
/// code that does.
const UNDER_A_DRIVER_FILES: &[&str] = &[
    "kernel/src/runtime/host_fns.rs",
    "kernel/src/trap.rs",
    "kernel/src/kputc.rs",
    "kernel/src/sbi.rs",
    "kernel/src/validate.rs",
    "kernel/src/error.rs",
    "kernel/src/board.rs",
];

/// Whole directories scanned the same way, so a new file in them is
/// covered without editing this test. `cap/syscall.rs` is checked by
/// its own test below.
const UNDER_A_DRIVER_DIRS: &[&str] = &["kernel/src/cap", "kernel/src/mmio"];

/// The file allowed to name `tier2_net`, under the guard below.
const SYSCALL: &str = "kernel/src/cap/syscall.rs";

/// The guard at the top of `close_capless_sockets`.
const DRAIN_GUARD: &str =
    "if caller == super::boot::PROC_ID_TIER2_NET || caller == super::boot::PROC_ID_TIER2_UART";

/// Names that would mean entering a driver handle.
const HANDLES: &[&str] = &["tier2_uart", "tier2_net"];

/// Does `src` refer to the kernel's scheduler module? Matches `sched`
/// used as a path segment or a grouped import (`crate::sched`,
/// `super::sched`, `use crate::{kprintln, sched}`), but not the pure
/// `wari_sched` crate nor words such as "scheduler".
fn names_kernel_scheduler(src: &str) -> bool {
    let bytes = src.as_bytes();
    src.match_indices("sched").any(|(i, _)| {
        let before = if i == 0 { b' ' } else { bytes[i - 1] };
        let after = bytes.get(i + "sched".len()).copied().unwrap_or(b' ');
        let starts_word = !(before.is_ascii_alphanumeric() || before == b'_');
        let ends_segment = matches!(after, b':' | b'}' | b',' | b';');
        starts_word && ends_segment
    })
}

fn read(rel: &Path) -> String {
    std::fs::read_to_string(workspace_root().join(rel)).unwrap_or_else(|e| {
        panic!(
            "{} missing ({e}); update this test if it moved",
            rel.display()
        )
    })
}

fn under_a_driver() -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = UNDER_A_DRIVER_FILES.iter().map(|f| f.into()).collect();
    for dir in UNDER_A_DRIVER_DIRS {
        let entries = std::fs::read_dir(workspace_root().join(dir))
            .unwrap_or_else(|e| panic!("{dir} missing ({e})"));
        for entry in entries.flatten() {
            let path = Path::new(dir).join(entry.file_name());
            if path.extension().is_some_and(|x| x == "rs") && path != Path::new(SYSCALL) {
                files.push(path);
            }
        }
    }
    files
}

#[test]
fn code_that_runs_under_a_driver_never_enters_a_handle_or_the_scheduler() {
    let files = under_a_driver();
    assert!(
        files.len() > UNDER_A_DRIVER_FILES.len(),
        "directory scan found nothing"
    );
    for rel in files {
        let src = read(&rel);
        for name in HANDLES {
            assert!(
                !src.contains(name),
                "{} names `{name}`: code that runs while a Tier-2 export is \
                 executing must not enter a driver handle (INV-14)",
                rel.display()
            );
        }
        assert!(
            !names_kernel_scheduler(&src),
            "{} names the kernel scheduler: code under a driver export must not \
             run Tier-1 code (INV-14)",
            rel.display()
        );
    }
}

#[test]
fn the_capless_socket_drain_still_refuses_tier2_callers() {
    let src = read(Path::new(SYSCALL));
    assert!(
        src.contains(DRAIN_GUARD),
        "close_capless_sockets lost its Tier-2 guard: a driver's cap_revoke or \
         cap_delete would enter tier2_net from under the driver (INV-14)"
    );
}

#[test]
fn no_tier2_linker_gets_a_tier1_socket_import() {
    let src = read(Path::new("kernel/src/runtime/host_fns.rs"));
    assert!(
        !src.contains("\"net_socket_"),
        "host_fns.rs registers a net_socket_* import for Tier-2: that is a direct \
         path from a driver into tier2_net (INV-14)"
    );
}

/// The checks must be able to fire: known positives are caught.
#[test]
fn the_tripwire_catches_known_positives() {
    let wasi = read(Path::new("kernel/src/runtime/wasi.rs"));
    assert!(
        HANDLES.iter().any(|name| wasi.contains(name)),
        "wasi.rs (Tier-1 fd_write -> tier2_uart::write) should match; pick another control"
    );
    assert!(names_kernel_scheduler("use crate::{kprintln, sched};"));
    assert!(names_kernel_scheduler("crate::sched::run();"));
    assert!(names_kernel_scheduler("super::sched::yield_now()"));
    assert!(!names_kernel_scheduler("use wari_sched::utrap;"));
    assert!(!names_kernel_scheduler("// the scheduler runs later"));
}
