// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial Tier-1 pair: blocks on IPC tens of thousands of times.
//!
//! Every IPC block suspends the tenant through a wasmi host error,
//! and wasmi 0.32.3 boxes that error on the kernel heap. Before
//! PM-115 the kernel heap never took a block back, so a tenant that
//! looped on IPC drained it for every tenant on the board. Two baked
//! instances share one Endpoint, role-split by `proc_self()`:
//!
//! - the **client** (`cap::boot::PROC_ID_TIER1_IPCFLOOD_CLIENT`)
//!   `ipc_call`s [`ROUNDS`] times;
//! - the **server** `ipc_recv`s and `ipc_reply`s as many times.
//!
//! The kernel reports its heap cursor every few thousand blocks
//! (`runtime::tier1_pool`); `tests/security/tests/ipc_block_no_leak.rs`
//! checks the cursor stays flat and the run ends cleanly.
//!
//! Skeleton shared with `apps/sockleak` (panic handler, WASI imports,
//! manifest): duplicated on purpose, each probe is a self-contained
//! cdylib with no code in common worth a crate.

#![no_std]
#![no_main]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    // SAFETY: extern host fn; terminates this instance non-zero.
    unsafe { wasi::proc_exit(1) };
}

mod wasi {
    // WASI Preview 1 imports (stdout + exit), bound by the kernel
    // under `wasi_snapshot_preview1`.
    #[link(wasm_import_module = "wasi_snapshot_preview1")]
    extern "C" {
        pub fn fd_write(fd: u32, iovs: *const Iovec, iovs_len: u32, nwritten: *mut u32) -> u32;
        pub fn proc_exit(code: u32) -> !;
    }

    #[link(wasm_import_module = "wari")]
    extern "C" {
        /// Send the 40-byte message at `msg_ptr` over the Endpoint cap
        /// at `slot` and wait for the reply, written back in place.
        pub fn ipc_call(slot: u32, msg_ptr: u32) -> i32;
        /// Wait for a message on the Endpoint cap at `slot`.
        pub fn ipc_recv(slot: u32, msg_ptr: u32) -> i32;
        /// Answer the caller the last `ipc_recv` delivered.
        pub fn ipc_reply(slot: u32, msg_ptr: u32) -> i32;
        /// The caller's proc id.
        pub fn proc_self() -> i32;
    }

    /// WASI Preview 1 `iovec` — `(buf, buf_len)`.
    #[repr(C)]
    pub struct Iovec {
        pub buf: *const u8,
        pub buf_len: u32,
    }
}

/// Round trips the pair makes. Each round blocks the pair about
/// twice, and before PM-115 each block leaked 176 B, so 60 000 rounds
/// ask for about 21 MiB of a 16 MiB kernel heap: the run cannot end
/// cleanly unless the kernel takes the blocks back.
const ROUNDS: u32 = 60_000;

/// Slot of the kernel-installed flood Endpoint cap
/// (`cap::boot::SLOT_IPC`, the same slot the hello pair uses).
const SLOT_IPC: u32 = 3;

/// Proc id of the client (`cap::boot::PROC_ID_TIER1_IPCFLOOD_CLIENT`).
/// The other instance serves.
const CLIENT_PROC: i32 = 12;

/// Bytes in an IPC message: badge (8) and four words.
const MSG_BYTES: usize = 40;

// Console lines. The security test matches on these; keep them in
// step with `tests/security/src/lib.rs::markers`.
const DONE: &[u8] = b"[ipcflood] done\r\n";
const FAILED: &[u8] = b"[ipcflood] ipc error\r\n";

fn print(s: &[u8]) {
    let iov = wasi::Iovec {
        buf: s.as_ptr(),
        buf_len: s.len() as u32,
    };
    let mut nwritten: u32 = 0;
    // SAFETY: extern host fn; the kernel validates the iovec against
    // our linear memory.
    let _ = unsafe { wasi::fd_write(1, &iov, 1, &mut nwritten) };
}

/// WASI module entry point. Never returns.
#[no_mangle]
pub extern "C" fn _start() -> ! {
    let mut msg = [0u8; MSG_BYTES];
    let ptr = msg.as_mut_ptr() as u32;
    // SAFETY: extern host fn; no arguments.
    let client = unsafe { wasi::proc_self() } == CLIENT_PROC;
    let mut ok = true;
    for _ in 0..ROUNDS {
        // SAFETY: extern host fns; the kernel cap-checks the Endpoint
        // at SLOT_IPC and validates `ptr` against our linear memory.
        let rc = unsafe {
            if client {
                wasi::ipc_call(SLOT_IPC, ptr)
            } else {
                match wasi::ipc_recv(SLOT_IPC, ptr) {
                    0 => wasi::ipc_reply(SLOT_IPC, ptr),
                    e => e,
                }
            }
        };
        if rc != 0 {
            ok = false;
            break;
        }
    }
    print(if ok { DONE } else { FAILED });
    // SAFETY: extern host fn; terminates this instance.
    unsafe { wasi::proc_exit(0) }
}

// ── Module manifest ──────────────────────────────────────────────
//
// Complete import/export surface, cross-checked by
// `scripts/sign-module` before signing (INV-11's gate; INV-24's
// one-source discipline).
#[link_section = "wari_driver_manifest"]
#[used]
static WARI_MANIFEST: [u8; wari_driver_iface::manifest_size(1, 6)] = {
    use wari_driver_iface::FuncSig::{U32Unit, U32x4I32, U32xU32I32, UnitI32, UnitUnit};
    wari_driver_iface::build_manifest::<{ wari_driver_iface::manifest_size(1, 6) }>(
        wari_driver_iface::DriverKind::Tier1App,
        &[(b"_start", UnitUnit)],
        &[
            (b"wasi_snapshot_preview1", b"fd_write", U32x4I32),
            (b"wasi_snapshot_preview1", b"proc_exit", U32Unit),
            (b"wari", b"ipc_call", U32xU32I32),
            (b"wari", b"ipc_recv", U32xU32I32),
            (b"wari", b"ipc_reply", U32xU32I32),
            (b"wari", b"proc_self", UnitI32),
        ],
    )
};
