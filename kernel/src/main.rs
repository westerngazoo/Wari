//! Wari kernel — Tier 0 entry point.
//!
//! This file is the kernel crate's root. It declares modules, sets up
//! the `no_std` / `no_main` environment, and provides the panic handler.
//!
//! The actual boot sequence lives in `boot.rs` as a list of named stages
//! with documented pre- and post-conditions (goose-os pattern; see
//! book Part 1, Ch 4 "Inheritance from Goose").
//!
//! Phase 0 PR 1: boot.S lands hart 0 in `kmain`, which prints the
//! banner and halts. Paging, trap vector, wasmi, and everything else
//! lands in later PRs per the approved Phase-0 plan.

#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

// ── Platform selection is mandatory and exclusive ────────────────
//
// Exactly one of `qemu` / `vf2` must be active. Without this guard a
// build with no platform feature compiles cleanly and silently takes
// every `cfg(not(feature = "vf2"))` arm — i.e. it *becomes* a QEMU
// build. The failure mode is brutal on real hardware: `UART_REG_STRIDE`
// would be 1 instead of 4, so the console is dead before a single
// diagnostic can print, and you debug a silent board with no output.
//
// This matters most for the next board. A third platform that forgets
// to add its arm somewhere should fail to compile, loudly, at the line
// that forgot — not boot into a subtly wrong configuration.
// The security-probe kernel embeds an unsigned wasm chosen at build
// time by a test. It must never reach hardware.
#[cfg(all(feature = "sec-probes", not(feature = "qemu")))]
compile_error!(
    "feature `sec-probes` is for the QEMU security harness only \
     (tests/security); it cannot be combined with a hardware platform."
);
#[cfg(not(any(feature = "qemu", feature = "vf2", feature = "r2s")))]
compile_error!(
    "no platform feature selected: build with --features qemu, vf2, or r2s \
     (scripts/build.sh / make set this per target). A featureless build would \
     silently take the QEMU arm of every cfg and produce a kernel with the wrong \
     UART stride, linker script, and driver blob."
);
#[cfg(any(
    all(feature = "qemu", feature = "vf2"),
    all(feature = "qemu", feature = "r2s"),
    all(feature = "vf2", feature = "r2s")
))]
compile_error!(
    "qemu, vf2, and r2s are mutually exclusive: exactly one platform per kernel image."
);

use core::panic::PanicInfo;

// Assemble boot.S into the crate. Keeps the build single-step (no
// build.rs, no cc crate). The linker script's `KEEP(*(.text.entry))`
// places the resulting `_start` at the load address.
// qemu + vf2 use boot.S: park every hart whose id != the linker's
// `_boot_hart_id` (a known constant on those boards). r2s uses a
// bring-up variant that ELECTS the boot hart at runtime — its boot hart
// is not yet known, and guessing wrong makes boot.S silently park the
// real one (no banner). See boot-r2s.S and docs/r2s-bringup.md.
#[cfg(not(feature = "r2s"))]
core::arch::global_asm!(include_str!("boot.S"));
#[cfg(feature = "r2s")]
core::arch::global_asm!(include_str!("boot-r2s.S"));

// Module skeleton — populated per the approved Phase-0 plan.
mod abi;
mod banner_art;
mod board;
mod boot;
mod cap;
mod error;
mod ipc;
mod kputc;
mod mem;
mod mmio;
mod runtime;
mod sbi;
mod sched;
mod trap;
#[cfg(feature = "umode")]
mod umode;
#[cfg(feature = "umode-bench")]
mod umode_bench;
mod validate;

/// Build identifier string — supplied by the Makefile via the
/// `WARI_BUILD` env var. Falls back to `"dev"` for ad-hoc builds
/// (e.g. `cargo build` without going through make).
const BUILD: &str = match option_env!("WARI_BUILD") {
    Some(s) => s,
    None => "dev",
};

/// Full, self-identifying build id — `<number>-<branch-slug>`, e.g.
/// `157-phase-2-net-quiet-release-console`. Distinct across branches, so
/// the boot banner is unambiguous even when two branches reach the same
/// numeric build (the bare number collides — this is the fix). Set by the
/// build scripts alongside `WARI_BUILD`; falls back to the bare number for
/// ad-hoc `cargo build`. The numeric `BUILD` still drives the
/// release-verify / stale-driver guard, which grep an exact number.
const BUILD_ID: &str = match option_env!("WARI_BUILD_ID") {
    Some(s) => s,
    None => BUILD,
};

/// Greppable build tag baked into the kernel ELF so `wari status`
/// (and any external tooling) can extract the actual build number
/// the binary was compiled with — independent of `.build_number`,
/// which lives in the working tree and can drift. Format:
/// `WARI-BUILD-TAG-<n>` followed by a NUL byte.
///
/// `#[used]` keeps the link-time GC from stripping it; the unique
/// `WARI-BUILD-TAG-` prefix makes `strings | grep` unambiguous.
#[used]
#[no_mangle]
pub static WARI_BUILD_TAG: [u8; 64] = {
    let mut buf = [0u8; 64];
    let prefix = b"WARI-BUILD-TAG-";
    let suffix = BUILD.as_bytes();
    let mut i = 0;
    while i < prefix.len() {
        buf[i] = prefix[i];
        i += 1;
    }
    let mut j = 0;
    while j < suffix.len() && i < buf.len() - 1 {
        buf[i] = suffix[j];
        i += 1;
        j += 1;
    }
    buf
};

/// Greppable full build id — `WARI-BUILD-ID-<number>-<branch-slug>` — so
/// tooling (and `strings`) can extract the exact build, branch included,
/// distinct from the numeric `WARI-BUILD-TAG` the release-verify greps.
/// Buffer is larger because the branch slug can be long.
#[used]
#[no_mangle]
pub static WARI_BUILD_ID_TAG: [u8; 96] = {
    let mut buf = [0u8; 96];
    let prefix = b"WARI-BUILD-ID-";
    let suffix = BUILD_ID.as_bytes();
    let mut i = 0;
    while i < prefix.len() {
        buf[i] = prefix[i];
        i += 1;
    }
    let mut j = 0;
    while j < suffix.len() && i < buf.len() - 1 {
        buf[i] = suffix[j];
        i += 1;
        j += 1;
    }
    buf
};

/// Boot hart id, selected at compile time. Mirrors the linker
/// script's `_boot_hart_id` (`0` on QEMU virt, `1` on VF2) — both
/// truths come from the same `--features vf2` build switch, so
/// keeping them in sync is a build-time concern. We don't read the
/// `a0` passed by OpenSBI because some OpenSBI ports (notably
/// VF2's StarFive build) leave `a0` with junk by the time the Rust
/// prologue saves it for kprintln, producing nonsense like
/// `hart 100000` at boot. We don't read the linker symbol itself
/// because PC-relative addressing in the medany code model can't
/// reach an absolute symbol at value 0/1 from the kernel base.
const BOOT_HART_ID: usize = board::BOARD.boot_hart_id;

/// Orange Pi R2S first-light halt (roadmap p3b, `docs/r2s-bringup.md`).
///
/// `kmain` calls this immediately after `mem::kvm::init`, having run
/// only code that depends on the board-descriptor fields **sourced**
/// from the mainline `spacemit,k1` device tree (UART base + stride,
/// PLIC base, DRAM origin, Sv39). A clean banner plus these lines on a
/// real R2S therefore proves those constants. We halt here because every
/// field the next boot step needs — `plic_hart_context`, the NIC
/// windows, the Tier-2 driver blobs — is a SENTINEL in
/// `wari_validate::board::R2S`, DT-blocked until this board's own device
/// tree is read. Printing the live boot hart also captures one of those
/// blocked values (`boot_hart_id`) for the operator.
#[cfg(feature = "r2s")]
fn r2s_first_light(hart_id: usize) -> ! {
    kprintln!("[r2s] first-light OK: UART + DRAM + Sv39 MMU proven (sourced K1 constants).");
    kprintln!("[r2s] booted on hart {} — record this as boot_hart_id.", hart_id);
    kprintln!("[r2s] halting before PLIC + drivers (device-tree-blocked). Capture");
    kprintln!("[r2s] boot.log + board.dts next; see docs/r2s-bringup.md.");
    loop {
        // SAFETY: INV-7 — wfi is an S-mode instruction in S-mode.
        unsafe {
            core::arch::asm!("wfi");
        }
    }
}

/// Kernel entry point, called from `boot.S` after OpenSBI hands
/// control to S-mode and the boot stack is set up. Never returns.
///
/// # Safety
///
/// First Rust code to run after OpenSBI. Interrupts disabled, MMU
/// off, only the kernel image mapped. `.bss` has already been zeroed
/// by `boot.S`.
#[no_mangle]
// `r2s` diverges early via `r2s_first_light` (defined above), so the
// full boot stack after the halt is intentionally unreachable on that
// platform only.
#[cfg_attr(feature = "r2s", allow(unreachable_code))]
pub extern "C" fn kmain(_hart_id: usize, _dtb_addr: usize) -> ! {
    mmio::uart_ns16550::init();
    boot::stage_banner(BUILD_ID, BOOT_HART_ID);

    if let Err(e) = mem::kvm::init() {
        kprintln!("MMU init failed: {:?}", e);
        loop {
            // SAFETY: INV-7 — wfi is an S-mode instruction in S-mode.
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }

    // R2S first-light halt (roadmap p3b). Everything above uses ONLY the
    // board-descriptor fields sourced from the `spacemit,k1` device tree
    // (UART base/stride, PLIC base, DRAM origin, Sv39). We stop here —
    // before `plic::init` (needs the DT-blocked `plic_hart_context`) and
    // the Tier-2 drivers (none exist for the Ky X1 yet). See
    // `r2s_first_light` and `docs/r2s-bringup.md`.
    #[cfg(feature = "r2s")]
    r2s_first_light(_hart_id); // diverges; the boot stack below is unreachable on r2s

    trap::install();
    // ADR-004 step 1: U-mode round trip and hostile-stub kill, before any
    // interrupt source is enabled.
    #[cfg(feature = "umode")]
    umode::self_test();
    // ADR-004 step-2 measurement gate (diagnostic builds only).
    #[cfg(feature = "umode-bench")]
    umode_bench::run();
    mmio::plic::init();
    kprintln!("mmu OK, traps installed, plic up");

    if let Err(e) = cap::boot::init_root_caps() {
        kprintln!("cap pools init failed: {:?}", e);
        loop {
            // SAFETY: INV-7 — wfi is an S-mode instruction in S-mode.
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }
    kprintln!("cap pools initialized");

    if let Err(e) = runtime::run_tier2_uart() {
        kprintln!("wari runtime: tier-2 uart load failed: {:?}", e);
        loop {
            // SAFETY: INV-7 — wfi is an S-mode instruction in S-mode.
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }
    kprintln!("tier-2 uart driver loaded");

    if let Err(e) = runtime::run_tier2_net() {
        kprintln!("wari runtime: tier-2 net load failed: {:?}", e);
        loop {
            // SAFETY: INV-7 — wfi is an S-mode instruction in S-mode.
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }
    kprintln!("tier-2 net driver loaded");

    // Everything an interrupt handler can touch is now initialized, so
    // it is safe to let interrupts actually be delivered. This is
    // deliberately the LAST boot step: `sie.SEIE` has been set since
    // `plic::init`, but `sstatus.SIE` was never set anywhere, so from
    // Phase 0 through build 154 no asynchronous interrupt was ever
    // taken. The kernel was cooperative by accident rather than by
    // design, and the console UART's RX interrupt — asserted since
    // `uart_ns16550::init` enabled IER.ERBFI — went nowhere.
    //
    // The visible consequence was the reboot key: Ctrl-R was only read
    // by the idle loop's polling `try_read_byte`, which is reached
    // solely after every tenant exits. Press it while a tenant is
    // running — most of a minute during the HTTP accept window — and
    // the byte was simply discarded. With delivery on, `plic::dispatch`
    // handles UART RX in trap context, so the key works regardless of
    // what the scheduler is doing.
    mmio::plic::enable_supervisor_interrupts();
    kprintln!("interrupts enabled (Ctrl-R reboots from any state)");

    // Register the Tier-2 driver as a "library" process and the
    // two Tier-1 hello instances as Ready tenants, then hand off
    // to the scheduler. The scheduler runs each Tier-1 in proc_id
    // order; cap isolation between them is enforced by the
    // per-instance CSpaces populated in `cap::boot::init_root_caps`.
    if let Err(e) = sched::register_library(
        cap::PROC_ID_TIER2_UART,
        cap::Tier::Two,
        cap::ModuleId::Tier2Uart,
    ) {
        kprintln!("wari sched: tier-2 uart register failed: {:?}", e);
        loop {
            // SAFETY: INV-7 — wfi is S-mode.
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }
    if let Err(e) = sched::register_library(
        cap::PROC_ID_TIER2_NET,
        cap::Tier::Two,
        cap::ModuleId::Tier2Net,
    ) {
        kprintln!("wari sched: tier-2 net register failed: {:?}", e);
        loop {
            // SAFETY: INV-7 — wfi is S-mode.
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }
    if let Err(e) = sched::register_tenant(
        cap::PROC_ID_TIER1_HELLO,
        cap::Tier::One,
        cap::ModuleId::Tier1Hello,
    ) {
        kprintln!("wari sched: tier-1 A register failed: {:?}", e);
        loop {
            // SAFETY: INV-7 — wfi is S-mode.
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }
    if let Err(e) = sched::register_tenant(
        cap::PROC_ID_TIER1_HELLO_B,
        cap::Tier::One,
        cap::ModuleId::Tier1Hello,
    ) {
        kprintln!("wari sched: tier-1 B register failed: {:?}", e);
        loop {
            // SAFETY: INV-7 — wfi is S-mode.
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }
    // Full-pool path of the kernel heap (PM-115): a host fn must
    // refuse to block a tenant when the small-block pool cannot take
    // the suspension. No tenant can fill the pool in a test run, so
    // the refusal is exercised here, on the real pool, at every boot.
    if runtime::heap::self_test() {
        kprintln!("[heap] self-test: a full small-block pool refuses a suspension");
    } else {
        kprintln!("[heap] self-test FAILED: full-pool refusal is broken");
    }

    // The shipped kernel's own probes and demo modules. A
    // security-probe kernel registers none of them: the probe in the
    // two demo slots has the board to itself.
    #[cfg(not(feature = "sec-probes"))]
    register_boot_probes();
    // The probe's whole cost to the kernel heap is the difference
    // between this line and the one after the scheduler returns.
    #[cfg(feature = "sec-probes")]
    report_heap("before probes");

    if let Err(e) = sched::run() {
        kprintln!("wari sched: run failed: {:?}", e);
        loop {
            // SAFETY: INV-7 — wfi is S-mode.
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }
    #[cfg(feature = "sec-probes")]
    report_heap("after probes");
    runtime::events::boot_summary();
    kprintln!("[sched] all tenants exited, idling (Ctrl-R = reboot)");

    // Idle loop. Two responsibilities:
    //   1. Drive smoltcp's Interface::poll if the net driver is
    //      installed (Phase-1b idle-loop polling per PR Net-5b).
    //   2. Watch UART RX for Ctrl-R (0x12) → SBI cold reboot. This
    //      restores goose-os's reset-key affordance. Busy-polled
    //      because UART RX isn't yet routed through the PLIC; a
    //      future PR can wire IRQ-driven `wfi` to drop the busy
    //      cost.
    let net_up = runtime::tier2_net::is_installed();
    // UART-RX trace (debug-kernel builds): heartbeat every 10 s of
    // monotonic time. Proves (a) the idle loop is alive, (b) the
    // rdtime-derived clock runs at wall speed (stopwatch the line
    // spacing), and (c) how LSR reads under 8-bit vs 32-bit access —
    // hold any key ≥ 10 s and compare bit 0 (DR) in both lanes. See
    // uart_ns16550::debug_lsr_snapshot for why the widths may differ
    // on the JH7110 DW8250.
    const HEARTBEAT_MS: u64 = 10_000;
    let mut next_beat: u64 = 0;
    loop {
        if net_up {
            // Shared monotonic tick — also consumed by the
            // Phase-1c HTTP-demo host fns (`net_socket_accept`,
            // `net_socket_send_canned`). Pulling the counter into
            // a shared helper keeps smoltcp's perceived clock
            // monotonic across both kmain idle ticks and inline
            // host-fn driven polls.
            // SAFETY: INV-1 + INV-8 + INV-14. `net_up` means `install`
            // has run, and the idle loop runs under no driver export.
            let _ = unsafe { runtime::tier2_net::poll(runtime::tier2_net::next_tick()) };
        }
        let now = runtime::tier2_net::next_tick();
        if now >= next_beat {
            next_beat = now + HEARTBEAT_MS;
            let (_l8, _l32) = mmio::uart_ns16550::debug_lsr_snapshot();
            kdebug!(
                uart,
                "[idle] t={}ms lsr8={:#04x} lsr32={:#010x}",
                now,
                _l8,
                _l32
            );
        }
        if let Some(b) = mmio::uart_ns16550::try_read_byte() {
            if b == 0x12 {
                kprintln!("\r\n[reboot] Ctrl-R received, restarting via SBI...");
                sbi::system_reset();
            }
            // Echo every non-Ctrl-R byte so the operator can see
            // whether keypresses reach the kernel at all (the
            // terminal → adapter → DW8250 → try_read_byte path).
            kdebug!(uart, "rx byte={:#04x} t={}ms", b, now);
        }
    }
}

/// Register the shipped kernel's boot-time probes and demo modules.
///
/// Infallible by design: a failed registration is reported on the
/// console and costs that probe, never the boot.
#[cfg(not(feature = "sec-probes"))]
fn register_boot_probes() {
    // Socket-leak probes (`apps/sockleak`): two baked tenants that
    // take every free socket and trap. B gets one only if the kernel
    // released A's at its death — checked on every boot and by
    // tests/security/tests/socket_release_on_fault.rs. A failed
    // registration costs the probe, not the boot.
    for pid in [cap::PROC_ID_TIER1_SOCKLEAK_A, cap::PROC_ID_TIER1_SOCKLEAK_B] {
        if let Err(e) = sched::register_tenant(pid, cap::Tier::One, cap::ModuleId::Tier1SockLeak) {
            kprintln!(
                "wari sched: socket-leak probe {} register failed: {:?}",
                pid,
                e
            );
        }
    }
    // IPC-flood probe (`apps/ipcflood`, PM-115): a client and a server
    // that block on IPC tens of thousands of times. The kernel heap
    // must stay flat across them (tier1_pool reports its cursor);
    // checked by tests/security/tests/ipc_block_no_leak.rs. A failed
    // registration costs the probe, not the boot.
    for pid in [
        cap::PROC_ID_TIER1_IPCFLOOD_CLIENT,
        cap::PROC_ID_TIER1_IPCFLOOD_SERVER,
    ] {
        if let Err(e) = sched::register_tenant(pid, cap::Tier::One, cap::ModuleId::Tier1IpcFlood) {
            kprintln!(
                "wari sched: ipc-flood probe {} register failed: {:?}",
                pid,
                e
            );
        }
    }
    // Module-registry self-test (Phase-2 p2a): push the signed hello
    // envelope through the FULL runtime path — stage → ed25519 verify
    // → minimal-cap install → scheduler registration — as if it had
    // been uploaded over the wire. It then runs below alongside the
    // baked tenants, as the first module this kernel ever loaded at
    // runtime. Deliberate demonstration: it is the same binary as the
    // demo tenants but holds only stdout+exit, so its IPC and socket
    // calls are refused by the cap system while it runs and exits
    // cleanly. Retires into tests/integration/ when the wari-http
    // upload path becomes the real caller.
    match runtime::modreg::self_test_spawn() {
        Ok(_) => {}
        Err(e) => kprintln!("[modreg] self-test failed: {:?}", e),
    }
}

/// Print the kernel heap cursor, for a security test to read
/// (`tests/security/src/lib.rs::markers`).
#[cfg(feature = "sec-probes")]
fn report_heap(when: &str) {
    let (cursor, end) = runtime::heap::diagnostic_state();
    kprintln!("[heap] {}: cursor={:#x} end={:#x}", when, cursor, end);
}

/// Kernel panic handler.
///
/// Per CLAUDE R5, panics in the kernel are last-resort assertions
/// only. When one fires, we disable interrupts and halt — the system
/// is in an undefined state and attempting recovery is worse than
/// stopping.
#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        // SAFETY: INV-7 — wfi is an S-mode instruction in S-mode.
        unsafe {
            core::arch::asm!("wfi");
        }
    }
}
