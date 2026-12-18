// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial Tier-1 probe: the deepest cap chain a CSpace holds,
//! revoked in one call, then a send nobody will ever receive.
//!
//! Two resource-exhaustion attempts against the capability system and
//! the IPC path, run by `tests/security/tests/cap_chain_revoke.rs` in
//! a `sec-probes` kernel (the probe is not part of the shipped image):
//!
//! 1. **Longest revoke.** `cap_copy` makes the copy a child of its
//!    source, so copying slot after slot derives a chain as deep as
//!    the CSpace has free slots. `cap_revoke` on its head must take
//!    the whole chain in one host call and leave the kernel-installed
//!    cap it was derived from alone. A revoke that recursed per level,
//!    or stopped early, shows here.
//! 2. **Send with no receiver.** The attacker instance
//!    ([`ATTACKER_PROC`]) then `ipc_send`s on the shared Endpoint and
//!    nobody receives. It must park without holding the hart, and the
//!    kernel must notice it has nothing left to run rather than spin.
//!    The other instance exits 0 after its revoke: the well-behaved
//!    peer that has to get through the attack.
//!
//! Skeleton shared with `apps/sockleak` and `apps/ipcflood` (panic
//! handler, WASI imports, manifest): duplicated on purpose, each probe
//! is a self-contained cdylib with no code in common worth a crate.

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
        /// Same-rights duplicate of the cap at `src` into `target`,
        /// derived from it.
        pub fn cap_copy(src: u32, target: u32) -> i32;
        /// Remove the cap at `slot` and every cap derived from it.
        pub fn cap_revoke(slot: u32) -> i32;
        /// Write the 8-byte `CapInfo` of the cap at `slot` to `out`
        /// (byte 0 is the kind). 0 on success, an empty slot included.
        pub fn cap_lookup(slot: u32, out: *mut u8) -> i32;
        /// Send the 40-byte message at `msg_ptr` over the Endpoint cap
        /// at `slot`; returns once a receiver took it.
        pub fn ipc_send(slot: u32, msg_ptr: u32) -> i32;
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

/// Slot of the kernel-installed Endpoint cap (`cap::boot::SLOT_IPC`):
/// the chain's root, which the revoke must not touch.
const SLOT_IPC: u32 = 3;

/// First slot of the chain. Above the kernel-installed slots (stdout,
/// exit, Net, IPC), same choice as `apps/hello`.
const FIRST_CHAIN_SLOT: u32 = 8;

/// One past the last slot of a CSpace (`wari_cap::CSPACE_SLOTS`).
const CSPACE_SLOTS: u32 = 256;

/// Proc id of the instance that ends by sending with no receiver
/// (`cap::boot::PROC_ID_TIER1_HELLO`). The other one exits 0.
const ATTACKER_PROC: i32 = 2;

/// Bytes in an IPC message: badge (8) and four words.
const MSG_BYTES: usize = 40;

/// `CapInfo` kind of a slot that holds nothing (`CapKind::Empty`).
const KIND_EMPTY: u8 = 0;

/// Bytes of a `CapInfo` (`cap_lookup`'s out buffer).
const CAP_INFO_BYTES: usize = 8;

// Console lines. The security test matches on these; keep them in
// step with `tests/security/tests/cap_chain_revoke.rs`.
const CHAIN_FULL: &[u8] = b"[capchain] chain derived down to the last slot\r\n";
const CHAIN_SHORT: &[u8] = b"[capchain] chain stopped before the last slot\r\n";
const REVOKE_OK: &[u8] = b"[capchain] revoke took the whole chain and kept its root\r\n";
const REVOKE_BAD: &[u8] = b"[capchain] REVOKE WRONG: chain cap left or root gone\r\n";
const PEER_DONE: &[u8] = b"[capchain] peer done\r\n";
const SENDING: &[u8] = b"[capchain] sending with no receiver\r\n";
const SEND_RETURNED: &[u8] = b"[capchain] SEND RETURNED with nobody receiving\r\n";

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

/// Whether a cap sits at `slot`.
fn holds(slot: u32) -> bool {
    let mut info = [0u8; CAP_INFO_BYTES];
    // SAFETY: extern host fn; the kernel validates `out` against our
    // linear memory.
    let read = unsafe { wasi::cap_lookup(slot, info.as_mut_ptr()) } == 0;
    // An empty slot reads fine and reports kind `Empty`.
    read && info[0] != KIND_EMPTY
}

/// WASI module entry point. Never returns.
#[no_mangle]
pub extern "C" fn _start() -> ! {
    // 1. Derive slot from slot until the CSpace is full.
    let mut parent = SLOT_IPC;
    let mut last = SLOT_IPC;
    for slot in FIRST_CHAIN_SLOT..CSPACE_SLOTS {
        // SAFETY: extern host fn; the kernel cap-checks both slots.
        if unsafe { wasi::cap_copy(parent, slot) } != 0 {
            break;
        }
        parent = slot;
        last = slot;
    }
    let chain_held = (FIRST_CHAIN_SLOT..CSPACE_SLOTS).all(holds);
    print(if last == CSPACE_SLOTS - 1 && chain_held {
        CHAIN_FULL
    } else {
        CHAIN_SHORT
    });

    // 2. Revoke the head: the chain goes, the root stays.
    // SAFETY: extern host fn; the kernel cap-checks the slot.
    let revoked = unsafe { wasi::cap_revoke(FIRST_CHAIN_SLOT) } == 0;
    let chain_gone = !(FIRST_CHAIN_SLOT..CSPACE_SLOTS).any(holds);
    print(if revoked && chain_gone && holds(SLOT_IPC) {
        REVOKE_OK
    } else {
        REVOKE_BAD
    });

    // SAFETY: extern host fn; no arguments.
    if unsafe { wasi::proc_self() } != ATTACKER_PROC {
        print(PEER_DONE);
        // SAFETY: extern host fn; terminates this instance.
        unsafe { wasi::proc_exit(0) }
    }

    // 3. Send where nobody receives. Not expected to return.
    print(SENDING);
    let msg = [0u8; MSG_BYTES];
    // SAFETY: extern host fn; the kernel cap-checks the Endpoint at
    // SLOT_IPC and validates the pointer against our linear memory.
    let _ = unsafe { wasi::ipc_send(SLOT_IPC, msg.as_ptr() as u32) };
    print(SEND_RETURNED);
    // SAFETY: extern host fn; terminates this instance.
    unsafe { wasi::proc_exit(0) }
}

// ── Module manifest ──────────────────────────────────────────────
//
// Complete import/export surface, in the form `scripts/sign-module`
// cross-checks (INV-24's one-source discipline), kept although this
// probe is only ever baked raw into a `sec-probes` kernel.
#[link_section = "wari_driver_manifest"]
#[used]
static WARI_MANIFEST: [u8; wari_driver_iface::manifest_size(1, 7)] = {
    use wari_driver_iface::FuncSig::{U32Unit, U32x4I32, U32xU32I32, UnitI32, UnitUnit, U32I32};
    wari_driver_iface::build_manifest::<{ wari_driver_iface::manifest_size(1, 7) }>(
        wari_driver_iface::DriverKind::Tier1App,
        &[(b"_start", UnitUnit)],
        &[
            (b"wasi_snapshot_preview1", b"fd_write", U32x4I32),
            (b"wasi_snapshot_preview1", b"proc_exit", U32Unit),
            (b"wari", b"cap_copy", U32xU32I32),
            (b"wari", b"cap_revoke", U32I32),
            (b"wari", b"cap_lookup", U32xU32I32),
            (b"wari", b"ipc_send", U32xU32I32),
            (b"wari", b"proc_self", UnitI32),
        ],
    )
};
