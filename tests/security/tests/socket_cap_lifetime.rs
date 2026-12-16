// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial: a socket lives exactly as long as a cap names it
//! (INV-26), whichever way the tenant parts with the cap.
//!
//! ## What this test verifies
//!
//! Every socket call reaches the driver through a Socket cap, and a
//! tenant can drop or duplicate that cap with the generic cap
//! operations. `apps/sockleak` (two baked instances, every boot)
//! tries each and reports what the driver then has available:
//!
//! - **`cap_delete`** of every Socket cap: the sockets must come back.
//!   Before the fix the caps were freed and the driver sockets were
//!   not, so one tenant could empty the board for good.
//! - **`cap_copy`** then closing the original: the copy must keep the
//!   socket. Before the fix the driver socket was closed under the
//!   copy and handed out again, leaving the stale copy naming a
//!   socket that could by then belong to another tenant.
//! - **`cap_mint`** a child of a Socket cap, then **`cap_revoke`**
//!   the Socket cap: the cascade takes parent and child, and the
//!   socket must come back.
//! - **`cap_revoke`** of the Net cap (second instance, its last act):
//!   the Socket caps derived from it go with it. That instance cannot
//!   ask for sockets afterwards, so here the evidence is the kernel's
//!   own count of driver sockets it closed.
//!
//! `socket_release_on_fault.rs` covers the remaining way: dying with
//! the caps still held.
//!
//! The run needs a NIC: without one no socket can be created.

use std::time::Duration;

use wari_security_tests::{boot_kernel_capture_with_net, markers};

/// Both probes start once the IPC-flood pair ahead of them
/// (`apps/ipcflood`, lower proc ids) has finished, about 8 s into boot
/// on QEMU TCG; the budget covers a slow host.
const WALLCLOCK: Duration = Duration::from_secs(40);

#[test]
fn socket_is_closed_when_its_last_cap_goes_and_not_before() {
    let text = boot_kernel_capture_with_net(WALLCLOCK);

    assert!(
        text.contains(markers::BOOT_BANNER),
        "kernel did not boot:\n{text}",
    );

    // cap_delete: both instances got every socket back.
    assert!(
        !text.contains(markers::SOCKLEAK_DELETE_LEAK),
        "cap_delete left driver sockets allocated:\n{text}",
    );
    let delete_ok = text.matches(markers::SOCKLEAK_DELETE_OK).count();
    assert_eq!(
        delete_ok, 2,
        "expected the cap_delete case to pass in both probes, got {delete_ok}:\n{text}",
    );

    // cap_copy: a socket still named by a cap was never handed out.
    assert!(
        !text.contains(markers::SOCKLEAK_COPY_ALIAS),
        "a socket still held through a copied cap was handed out again:\n{text}",
    );
    let copy_ok = text.matches(markers::SOCKLEAK_COPY_OK).count();
    assert_eq!(
        copy_ok, 2,
        "expected the cap_copy case to pass in both probes, got {copy_ok}:\n{text}",
    );

    // cap_mint + cap_revoke of the Socket cap: the socket came back.
    assert!(
        !text.contains(markers::SOCKLEAK_REVOKE_LEAK),
        "cap_revoke of a Socket cap left the driver socket allocated:\n{text}",
    );
    let revoke_ok = text.matches(markers::SOCKLEAK_REVOKE_OK).count();
    assert_eq!(
        revoke_ok, 2,
        "expected the cap_revoke case to pass in both probes, got {revoke_ok}:\n{text}",
    );

    // PM-88: deleting the middle cap of a chain does not put the
    // grandchild out of the revoke's reach.
    assert!(
        !text.contains(markers::SOCKLEAK_ORPHAN_SETUP),
        "the PM-88 case could not build its cap chain, so it tested nothing:\n{text}",
    );
    assert!(
        !text.contains(markers::SOCKLEAK_ORPHAN_LEAK),
        "a cap survived the revoke of its ancestor after its parent was deleted:\n{text}",
    );
    let orphan_ok = text.matches(markers::SOCKLEAK_ORPHAN_OK).count();
    assert_eq!(
        orphan_ok, 2,
        "expected the PM-88 case to pass in both probes, got {orphan_ok}:\n{text}",
    );

    // ADR-006 step 2: each tenant's Net cap is badged with its proc id
    // and the badge survives a re-badge attempt (INV-15).
    for bad in [
        markers::SOCKLEAK_BADGE_WRONG,
        markers::SOCKLEAK_BADGE_REBADGED,
    ] {
        assert!(
            !text.contains(bad),
            "Net badge check failed ({bad}):\n{text}"
        );
    }
    let badge_ok = text.matches(markers::SOCKLEAK_BADGE_OK).count();
    assert_eq!(
        badge_ok, 2,
        "expected the Net badge check to pass in both probes, got {badge_ok}:\n{text}",
    );

    // ADR-006: a copy is derived from its source, so revoking the
    // source takes the copy — no revoked grant survives in a copy.
    assert!(
        !text.contains(markers::SOCKLEAK_COPY_SETUP),
        "the copy-then-revoke case could not make its copy, so it tested nothing:\n{text}",
    );
    assert!(
        !text.contains(markers::SOCKLEAK_COPY_SURVIVED),
        "a cap_copy survived the revoke of its source (revocation bypass):\n{text}",
    );
    let copy_revoked = text.matches(markers::SOCKLEAK_COPY_REVOKED_OK).count();
    assert_eq!(
        copy_revoked, 2,
        "expected the copy-then-revoke case to pass in both probes, got {copy_revoked}:\n{text}",
    );

    // cap_revoke of the Net cap: the kernel closed the sockets the
    // cascade orphaned.
    assert!(
        text.contains(markers::SOCKETS_CLOSED_AT_REVOKE),
        "cap_revoke of the Net cap did not close its sockets:\n{text}",
    );

    assert!(!text.contains("panicked at"), "rust panic:\n{text}");
}
