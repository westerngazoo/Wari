// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial: the deepest cap chain a tenant can derive is revoked
//! whole in one call, and a tenant sending where nobody receives is
//! abandoned instead of holding the kernel.
//!
//! ## What this test verifies
//!
//! Two tenants run `apps/capchain` in a `sec-probes` kernel. Each:
//!
//! 1. derives a chain from its Endpoint cap, slot after slot, until
//!    its CSpace is full (248 levels), then `cap_revoke`s the head.
//!    The probe checks that all 248 slots held a cap before, none
//!    does after, and the kernel-installed root is still there. `wari-cap` proves the
//!    walk is bounded on the host; this is the same walk through the
//!    host fn, on the kernel stack, from a tenant.
//! 2. the attacker (proc 2) `ipc_send`s on the shared Endpoint.
//!    Nobody receives, so it parks for good. The scheduler must see
//!    that nothing can run again and say so, not spin on a blocked
//!    tenant. The other instance exits 0 after its revoke: a peer
//!    that behaves gets through the attack.
//!
//! One blocked sender is all a tenant can do here: IPC is a
//! rendezvous, the first unreceived send parks the sender, so there
//! is no queue for a single tenant to flood.
//!
//! Attack class: resource exhaustion through kernel-side work that
//! grows with attacker-built state (seL4 bounds revoke with
//! preemption points for this reason), and through blocking forever
//! on IPC (the starvation the seL4 MCS work addresses).
//!
//! `ipc_send` had no adversarial test before this one.

use wari_security_tests::{boot_probe_kernel, build_probe_app, markers, DEFAULT_WALLCLOCK};

/// Tenants that run the probe (the two demo slots).
const PROBES: usize = 2;

// Console lines of `apps/capchain`; keep in step with its source.
const CHAIN_FULL: &str = "[capchain] chain derived down to the last slot";
const REVOKE_OK: &str = "[capchain] revoke took the whole chain and kept its root";
const REVOKE_BAD: &str = "[capchain] REVOKE WRONG";
const SENDING: &str = "[capchain] sending with no receiver";
const SEND_RETURNED: &str = "[capchain] SEND RETURNED";

const PEER_DONE: &str = "[capchain] peer done";

/// `kernel/src/sched`: nothing is runnable and the tenant left is
/// blocked for good.
const ABANDONED: &str = "1 tenant(s) permanently blocked";

#[test]
fn a_full_cap_chain_is_revoked_whole_and_a_stuck_sender_is_abandoned() {
    let text = boot_probe_kernel("capchain", &build_probe_app("capchain"), DEFAULT_WALLCLOCK);
    assert!(
        text.contains(markers::BOOT_BANNER),
        "kernel did not boot:\n{text}",
    );

    // 1. The chain reached the last slot and the revoke took it all.
    assert_eq!(
        text.matches(CHAIN_FULL).count(),
        PROBES,
        "each probe must fill its CSpace with one chain:\n{text}",
    );
    assert_eq!(
        text.matches(REVOKE_OK).count(),
        PROBES,
        "each revoke must take the whole chain and keep its root:\n{text}",
    );
    assert!(!text.contains(REVOKE_BAD), "revoke went wrong:\n{text}");

    // 2. The attacker parked on its send; it never completed.
    assert_eq!(
        text.matches(SENDING).count(),
        1,
        "the attacker must reach its send:\n{text}",
    );
    assert!(
        !text.contains(SEND_RETURNED),
        "a send completed with nobody receiving:\n{text}",
    );

    // The peer that behaves finished normally...
    assert!(
        text.contains(PEER_DONE) && markers::tier1_event(&text, markers::T1_EXIT_0),
        "the well-behaved peer did not reach exit(0):\n{text}",
    );

    // ...and the kernel noticed the stuck sender, reported it and
    // went on to idle.
    assert!(
        text.contains(ABANDONED),
        "the scheduler did not abandon the stuck sender:\n{text}",
    );
    assert!(
        text.contains(markers::HEAP_AFTER_PROBES),
        "the scheduler never returned:\n{text}",
    );
    assert!(!text.contains("panicked at"), "rust panic:\n{text}");
}
