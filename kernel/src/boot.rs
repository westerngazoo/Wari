// SPDX-License-Identifier: AGPL-3.0-only
//! Staged boot sequence — kernel entry to first Tier-1 WASM scheduled.
//!
//! Each stage is a standalone function with documented pre- and
//! post-conditions. Reading this file top-to-bottom gives a flat
//! table of contents for the boot sequence.
//!
//! Stage list:
//!
//!   1. `stage_uart`       — early console (allow panics to print)
//!   2. `stage_banner`     — Goosethropic goose + WARI, tagline, hart id, build info  ← landed
//!   3. `stage_interrupts` — trap vector, PLIC, timer, SIE on
//!   4. `stage_memory`     — physical page allocator + self-test
//!   5. `stage_mmu`        — Sv39 page tables + `csrw satp`
//!   6. `stage_runtime`    — wasmi embedding + WASI host fn table
//!   7. `stage_tier1_init` — load signed .wasm, spawn as PID 1
//!
//! Staging rule: a stage may not depend on a stage below it. Stage 7
//! never returns — it hands to the scheduler.

use crate::kprintln;

/// Print the Wari boot banner — the goose and "WARI by GOOSETHROPIC" in
/// ASCII art (`banner_art`) + tagline + build/hart line. Called once
/// from `kmain` immediately after UART init, before any other stage runs.
///
/// # Contract
///
/// - Precondition: UART MMIO init has run; `kprintln!` is functional.
/// - Postcondition: ~35 lines on the wire (the art is
///   `banner_art::BANNER_LINES`). Caller is responsible for any
///   subsequent log lines.
/// - Errors: none. UART writes are fire-and-forget; banner loss
///   under noisy boot is tolerable (downstream stages print their
///   own status, so the boot is still observable).
///
/// # Format choice
///
/// Pure-ASCII art (the Goosethropic goose over WARI), UTF-8
/// for the tagline. Chosen because:
///   - ASCII art renders on every 8N1 terminal (minicom, screen,
///     picocom, putty, raw `cat /dev/ttyS0`)
///   - The goose is the Goosethropic mark; the Andean identity stays in
///     the project name and the docs (PM-118 logo direction)
///   - The tagline declares The Geese Collective's voice before
///     any technical content
///
/// Cost: ~1 KB on the wire, ~92 ms at 115,200 baud, once per boot.
pub fn stage_banner(build: &str, hart_id: usize) {
    kprintln!();
    for line in crate::banner_art::BANNER_ART {
        kprintln!("{}", line);
    }
    kprintln!();
    kprintln!("  Soberanía tecnológica, tierra y libertad.");
    kprintln!("                          — The Geese Collective");
    kprintln!();
    kprintln!("Wari v0 build {} boot OK, hart {}", build, hart_id);
    if crate::runtime::sign::DEV_KEYS {
        kprintln!("!! DEV SIGNING KEY ACCEPTED - NOT FOR PRODUCTION");
    }
}
