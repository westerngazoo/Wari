// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial: the badge a receiver gets comes from the sender's
//! Endpoint cap, never from the sender's message (INV-15, PM-114).
//!
//! A badge exists to tell the receiver who sent a message (seL4: the
//! kernel delivers the badge of the cap the sender invoked). The two
//! `apps/hello` instances talk over the demo Endpoint: the planner
//! (proc 2) calls, the executor (proc 3) receives and replies. Each
//! side writes a bogus value into the badge field of every message it
//! sends, and checks that the other side's messages arrive with the
//! other side's proc id instead, which is the badge the kernel put on
//! each one's demo Endpoint cap. Before the fix the kernel passed the
//! sender's bytes through, so any tenant could pose as any other.

use std::time::Duration;

use wari_security_tests::{boot_kernel_capture_with_net, markers};

/// The exchange runs in the first second of boot; the budget covers a
/// slow TCG host.
const WALLCLOCK: Duration = Duration::from_secs(10);

#[test]
fn ipc_badge_is_sealed_by_the_kernel_both_ways() {
    let text = boot_kernel_capture_with_net(WALLCLOCK);
    for forged in [
        markers::IPC_SENDER_BADGE_FORGED,
        markers::IPC_REPLY_BADGE_FORGED,
    ] {
        assert!(
            !text.contains(forged),
            "a badge written by the sender reached the receiver ({forged}):\n{text}"
        );
    }
    assert!(
        text.contains(markers::IPC_SENDER_BADGE_SEALED),
        "the executor did not report the planner's sealed badge:\n{text}"
    );
    assert!(
        text.contains(markers::IPC_REPLY_BADGE_SEALED),
        "the planner did not report the executor's sealed badge:\n{text}"
    );
    for needle in ["panicked at", "[trap] exception"] {
        assert!(!text.contains(needle), "kernel failure `{needle}`:\n{text}");
    }
}
