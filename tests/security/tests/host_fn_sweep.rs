// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial: every Tier-1 host function, called with the same
//! hostile argument values, answers a typed errno and never takes the
//! kernel down; and no host function can be registered without a row
//! in this sweep.
//!
//! ## What this test verifies
//!
//! 1. **The table is complete.** Every `func_wrap("<module>", "<name>"`
//!    in `kernel/src/runtime/wasi.rs` (the Tier-1 linker) is a function
//!    `apps/hostsweep` calls, and every one in `host_fns.rs` (the
//!    Tier-2 linkers) is either one of those or listed in
//!    [`TIER2_ONLY`]. A new host function fails this test until it is
//!    added to the probe or to that list on purpose.
//! 2. **The sweep holds.** Two tenants run `apps/hostsweep` in a
//!    `sec-probes` kernel: slots 255, 256 and `u32::MAX`; pointers at
//!    `u32::MAX`, at the last byte of linear memory and straddling its
//!    end; a `ptr + len` that overflows `u32`; counts of 0 and
//!    `u32::MAX`. The probe judges each answer itself (a negative
//!    errno where the case allows nothing else) and prints
//!    `UNEXPECTED` otherwise; this test fails on that word, on a
//!    function that printed nothing, on a Tier-1 fault and on a
//!    panic. One instance also parks in `ipc_recv` with a buffer
//!    outside its memory while the other sends to it, then twice
//!    more with a sender waiting.
//!
//! 3. **A 129-parameter function runs.** A hand-assembled module whose
//!    `_start` calls a function of 129 parameters (wasmi
//!    `CVE-2024-28123`): both tenants must return and the kernel go on.
//!
//! ## What it does not cover
//!
//! - The functions in [`TIER2_ONLY`]: they are reachable only from
//!   signed Tier-2 modules, and the probe kernel runs Tier-1 only.
//!   Their shared halves (`cap_*`, `ring_*`) are swept through the
//!   Tier-1 linker, which binds the same `*_impl`.
//! - Arguments behind a cap the probe tenants do not hold (see
//!   `apps/hostsweep`, "Reach"): later arguments of `cap_*`,
//!   `net_socket_*` and `ipc_*` on a slot they own, and `event_read`'s
//!   pointer (it answers `E_PERM`, pinned, for want of an `EventLog`
//!   cap). A tenant holding those caps is the follow-up.
//!
//! Attack classes: wasmi `CVE-2024-28123` (more than 128 parameters),
//! io_uring `CVE-2023-2598` and the packet-socket `CVE-2017-7308`
//! family (unchecked lengths and offsets from userspace). Before this
//! file, `ipc_send` had a test only for its blocking behaviour, and
//! `ipc_recv`, `ipc_call`, `ipc_reply`, `event_read` and the
//! `net_socket_*` functions had none.

use std::collections::BTreeSet;
use std::time::Duration;

use wari_security_tests::{
    boot_probe_kernel, build_probe_app, markers, workspace_root, DEFAULT_WALLCLOCK,
};

/// Tenants that run the probe (the two demo slots).
const PROBES: usize = 2;

/// Budget for one boot: about a hundred console lines per tenant.
const WALLCLOCK: Duration = DEFAULT_WALLCLOCK;

/// `kernel/src/sched`: nothing is runnable and the tenant left is
/// blocked for good.
const ABANDONED: &str = "1 tenant(s) permanently blocked";

/// Senders left blocked for good by the receive refused above. Zero
/// once PM-133 is fixed.
const KNOWN_ABANDONED_SENDERS: usize = 1;

/// Host functions only a signed Tier-2 module can import, with the
/// reason none is swept here. Adding a name here is a decision, not a
/// convenience: say what covers it instead.
const TIER2_ONLY: &[&str] = &[
    // MMIO windows and driver diagnostics: Tier-2 drivers only.
    "mmio_write8",
    "mmio_read8",
    "net_mmio_write32",
    "net_mmio_read32",
    "drv_log_u32",
    "drv_trace_u32",
    // Notification and NIC plumbing: need a Notification / Nic cap
    // that only the kernel grants to a signed driver.
    "notification_wait",
    "notification_ack",
    "nic_set_mac",
    "nic_attach_queue",
    "nic_queue_notify",
    "nic_dma_set_buf",
    "nic_dma_status",
    "nic_attach_ring",
    "nic_ring_kick",
    "nic_ring_rewind",
];

/// The `(module, name)` of every non-comment `func_wrap` in `src`:
/// the first two string literals after the call, whether they sit on
/// the same line or on the next two.
fn registered(src: &str) -> BTreeSet<(String, String)> {
    let code: String = src
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut found = BTreeSet::new();
    for chunk in code.split("func_wrap(").skip(1) {
        let mut lits = chunk.split('"').skip(1).step_by(2);
        if let (Some(module), Some(name)) = (lits.next(), lits.next()) {
            found.insert((module.to_string(), name.to_string()));
        }
    }
    found
}

fn read_runtime(file: &str) -> String {
    let path = workspace_root().join("kernel/src/runtime").join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"))
}

#[test]
fn the_parser_finds_both_linkers_registrations() {
    // A parser that found nothing would make the completeness test
    // below vacuous.
    let tier1 = registered(&read_runtime("wasi.rs"));
    assert!(
        tier1.len() >= 22,
        "found only {} Tier-1 registrations, the parser is broken: {tier1:?}",
        tier1.len(),
    );
    assert!(tier1.contains(&("wari".into(), "ipc_send".into())));
    assert!(tier1.contains(&("wasi_snapshot_preview1".into(), "fd_write".into())));
    let tier2 = registered(&read_runtime("host_fns.rs"));
    assert!(tier2.contains(&("wari".into(), "mmio_write8".into())));
    assert!(tier2.contains(&("wari".into(), "nic_ring_kick".into())));
}

#[test]
fn no_host_function_is_registered_without_a_row_in_the_sweep() {
    let swept: BTreeSet<String> = registered(&read_runtime("wasi.rs"))
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    // Whitespace-free, so rustfmt's line breaks inside a call do not
    // matter.
    let probe: String = std::fs::read_to_string(workspace_root().join("apps/hostsweep/src/lib.rs"))
        .expect("cannot read apps/hostsweep/src/lib.rs")
        .split_whitespace()
        .collect();

    // proc_exit is how the probe ends; the others print a line each.
    for name in swept.iter().filter(|n| n.as_str() != "proc_exit") {
        assert!(
            probe.contains(&format!("report(\"{name}\"")),
            "Tier-1 host fn `{name}` has no case in apps/hostsweep: add one",
        );
    }

    for (_, name) in registered(&read_runtime("host_fns.rs")) {
        assert!(
            swept.contains(&name) || TIER2_ONLY.contains(&name.as_str()),
            "Tier-2 host fn `{name}` is neither swept through Tier-1 nor \
             listed in TIER2_ONLY: decide which, and say why",
        );
    }
    let tier2: BTreeSet<String> = registered(&read_runtime("host_fns.rs"))
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    for name in TIER2_ONLY {
        assert!(
            !swept.contains(*name),
            "`{name}` is a Tier-1 host fn now: take it off TIER2_ONLY",
        );
        assert!(
            tier2.contains(*name),
            "`{name}` is on TIER2_ONLY but no Tier-2 linker registers it any more",
        );
    }
}

#[test]
fn every_tier1_host_function_survives_the_hostile_values() {
    let text = boot_probe_kernel("hostsweep", &build_probe_app("hostsweep"), WALLCLOCK);
    assert!(
        text.contains(markers::BOOT_BANNER),
        "kernel did not boot:\n{text}",
    );

    assert!(
        !text.contains("UNEXPECTED"),
        "a host fn answered a hostile argument with something it must not:\n{text}",
    );
    assert!(
        !text.contains("panicked at"),
        "kernel panic during the sweep:\n{text}",
    );
    assert!(
        !markers::sched_tier1_faulted(&text),
        "a Tier-1 tenant faulted during the sweep:\n{text}",
    );
    assert_eq!(
        text.matches("[sweep] done").count(),
        PROBES - KNOWN_ABANDONED_SENDERS,
        "each tenant must reach the end of the sweep (the stranded \
         sender of PM-133 cannot):\n{text}",
    );

    // The rendezvous with an unreachable receive buffer. The parked
    // receiver resumed (its line exists; it reads rc=0 today although
    // its message was dropped, noted on PM-133) and its next receive,
    // with a sender waiting, was refused (`E_INVAL`, -2) and runs on.
    assert!(
        text.contains("[sweep] ipc_recv msg-max-parked rc="),
        "the parked receiver never resumed:\n{text}",
    );
    assert!(
        text.contains("[sweep] ipc_recv msg-max-sender-waiting rc=-2"),
        "a receiver with an unreachable buffer was not refused:\n{text}",
    );
    // Known defect, PM-133: the receiver took the parked sender off
    // the endpoint and then failed, so nothing can wake the sender.
    // This pins today's behaviour so it cannot get worse unnoticed;
    // the fix for PM-133 sets the constant to 0, and then both
    // tenants reach `[sweep] done`.
    assert_eq!(
        text.matches(ABANDONED).count(),
        KNOWN_ABANDONED_SENDERS,
        "PM-133: the sender of a refused receive is stranded:\n{text}",
    );

    // Every function printed at least one line. The two halves of the
    // rendezvous case run in one tenant each.
    let swept: BTreeSet<String> = registered(&read_runtime("wasi.rs"))
        .into_iter()
        .map(|(_, name)| name)
        .filter(|n| n != "proc_exit")
        .collect();
    for name in &swept {
        assert!(
            text.contains(&format!("[sweep] {name} ")),
            "`{name}` printed no result line:\n{text}",
        );
    }
}

/// Parameters of the function the wide module declares: one past the
/// 128 that wasmi's `CVE-2024-28123` mishandled.
const WIDE_PARAMS: usize = 129;

/// LEB128 of an unsigned 32-bit value.
fn leb(mut v: u32) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

/// One wasm section: id, LEB size, payload.
fn section(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![id];
    out.extend(leb(payload.len() as u32));
    out.extend_from_slice(payload);
    out
}

/// A module whose `_start` calls a function of [`WIDE_PARAMS`]
/// parameters:
///
/// ```wat
/// (module
///   (func $wide (param i32 × 129))
///   (func (export "_start") (call $wide (i32.const 0 × 129))))
/// ```
///
/// Hand-assembled, like `wari_security_tests::recursion_bomb`.
fn wide_call_module() -> Vec<u8> {
    let mut types = vec![0x02, 0x60];
    types.extend(leb(WIDE_PARAMS as u32));
    types.extend(std::iter::repeat_n(0x7f, WIDE_PARAMS)); // i32
    types.push(0x00); // no results
    types.extend([0x60, 0x00, 0x00]); // () -> ()

    let funcs = [0x02, 0x00, 0x01];
    let export = [0x01, 0x06, b'_', b's', b't', b'a', b'r', b't', 0x00, 0x01];

    let wide_body = [0x00, 0x0b]; // no locals, end
    let mut start_body = vec![0x00]; // no locals
    for _ in 0..WIDE_PARAMS {
        start_body.extend([0x41, 0x00]); // i32.const 0
    }
    start_body.extend([0x10, 0x00, 0x0b]); // call $wide, end
    let mut code = vec![0x02];
    code.extend(leb(wide_body.len() as u32));
    code.extend(wide_body);
    code.extend(leb(start_body.len() as u32));
    code.extend(start_body);

    let mut module = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    module.extend(section(0x01, &types));
    module.extend(section(0x03, &funcs));
    module.extend(section(0x07, &export));
    module.extend(section(0x0a, &code));
    module
}

#[test]
fn a_function_with_more_than_128_parameters_runs_and_the_kernel_survives() {
    let text = boot_probe_kernel("wide-call", &wide_call_module(), WALLCLOCK);
    assert!(
        text.contains(markers::BOOT_BANNER),
        "kernel did not boot:\n{text}",
    );
    assert!(
        !text.contains("panicked at"),
        "kernel panic on a 129-parameter function:\n{text}",
    );
    // wasmi 0.32 (past the fix for the CVE) instantiates the module
    // and runs the call: both tenants return from `_start`. If a
    // later engine refuses the module instead, this changes on
    // purpose; a kernel that stops answering must never be the way.
    assert_eq!(
        text.matches(markers::T1_RETURNED).count(),
        PROBES,
        "each wide-call tenant must run its 129-argument call and return:\n{text}",
    );
    assert!(
        !markers::sched_tier1_faulted(&text),
        "a wide-call tenant faulted:\n{text}",
    );
    assert!(
        text.contains("[sched] all tenants exited"),
        "the kernel did not get past the wide-call tenants:\n{text}",
    );
}
