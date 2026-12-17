// SPDX-License-Identifier: AGPL-3.0-only
//! WASI Preview 1 host functions exposed to Tier-1 WASM.
//!
//! Phase 0 surface (matches `docs/wasi-surface.md`):
//!   - `wasi_snapshot_preview1::fd_write(fd, iovs, iovs_len, nwritten) -> errno`
//!   - `wasi_snapshot_preview1::proc_exit(code) -> !`
//!
//! Both are gated by Tier-1 capabilities (`stdout`, `exit`). Failure
//! modes return WASI errnos to the calling module — never a kernel
//! panic (R5).
//!
//! ## Why `wasi_snapshot_preview1` as the import module name
//!
//! Picked: the standard WASI Preview 1 module name. Considered: a
//! Wari-private `wari_wasi` module name (rejected — would force every
//! Tier-1 toolchain to emit non-standard imports; defeats the
//! "WASI-compatible Tier-1" goal in `docs/wasi-surface.md`). Why this
//! won: maximum toolchain compatibility (wasi-libc, Rust's `std::io`,
//! Go's WASI target, etc.). Cost accepted: Wari must implement the
//! exact WASI P1 ABI shapes, not invent its own.
//!
//! ## Why single-iovec `fd_write`
//!
//! Picked: read only `iovs[0]` and ignore higher iovecs. Considered:
//! full iovec-array semantics (write each iovec sequentially, sum the
//! byte counts). Why this won: Phase 0 Simplicity First — the only
//! Tier-1 module is `apps/hello`, which always passes a single iovec.
//! A loop over up to 16 iovecs is ~30 LOC of marshalling per call;
//! defer until a second caller appears. Cost accepted: a Tier-1 module
//! that batched multiple iovecs would silently drop all but the first.
//! `nwritten` reflects the actual count written, so callers that check
//! `nwritten` against `iovs_len`-summed-buf_len would notice.
//!
//! ## Why `proc_exit` via `wasmi::Error::i32_exit`
//!
//! Picked: return `wasmi::Error::i32_exit(code as i32)` from the host
//! fn. The error unwinds the wasmi call stack; the kernel-side runner
//! (`runtime::run_tier1_hello`) inspects the resulting `Error` via
//! `i32_exit_status()`. Considered:
//!   - set a flag in `Tier1HostState.exit_code` and have the host fn
//!     return normally → rejected: the WASI spec says `proc_exit` does
//!     not return; returning normally would let the WASM module
//!     continue executing past the call, which would either trap on a
//!     bogus return type mismatch or behave undefined.
//!   - `wasmi::Error::host` with a custom HostError → workable but
//!     re-implements the i32-exit pattern wasmi already exposes for
//!     exactly this case (see `wasmi/src/error.rs`'s comment "This is
//!     usually used as return code by WASI applications").
//! Why this won: matches wasmi's first-class WASI exit support. The
//! kernel detects the exit cleanly via `i32_exit_status()`. Cost
//! accepted: we still also stash the code in `Tier1HostState.exit_code`
//! for diagnostic logging at the trap site.

#![allow(dead_code)]
#![allow(clippy::doc_lazy_continuation)]

use wasmi::{Caller, Error, Linker};

use crate::cap::Caps;
use crate::error::KernelError;
use crate::runtime::tier2_uart;

/// WASI Preview 1 errno: success.
pub const WASI_ESUCCESS: u32 = 0;
/// WASI Preview 1 errno: bad fd.
pub const WASI_EBADF: u32 = 8;
/// WASI Preview 1 errno: bad address (iovec OOB on linear memory).
pub const WASI_EFAULT: u32 = 21;
/// WASI Preview 1 errno: I/O error (driver-side failure).
pub const WASI_EIO: u32 = 29;
/// WASI Preview 1 errno: permission denied (capability not granted).
pub const WASI_EPERM: u32 = 63;

/// Per-instance host context for Tier-1 modules.
///
/// Carries the Tier-1 capability set and an exit-code latch the kernel
/// inspects after `proc_exit` traps the instance. `exit_code` is `None`
/// until `host_proc_exit` fires; the runner clears nothing afterward
/// (the instance is dropped immediately).
pub struct Tier1HostState {
    /// Capabilities granted to this instance at `load_tier1` time.
    pub caps: Caps,
    /// Set by `host_proc_exit` so the kernel-side runner can log the
    /// exit code in addition to inspecting `Error::i32_exit_status`.
    pub exit_code: Option<u32>,
}

/// Register Tier-1 WASI host fns into a fresh linker, with the
/// caller's `proc_id` baked into each closure via `move`.
///
/// # Contract
///
/// - Precondition: `linker` is freshly constructed.
/// - Postcondition: `wasi_snapshot_preview1::{fd_write, proc_exit}`
///   plus the cap-management `wari::cap_*` host fns are bound, all
///   carrying `proc_id` so cap checks reach the calling instance's
///   CSpace.
/// - Errors: `KernelError::BadWasm` if wasmi rejects any binding.
pub fn register_wasi_host_fns(
    linker: &mut Linker<Tier1HostState>,
    proc_id: u8,
) -> Result<(), KernelError> {
    let pid = proc_id;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_write",
            move |caller: Caller<'_, Tier1HostState>,
                  fd: u32,
                  iovs_ptr: u32,
                  iovs_len: u32,
                  nwritten_ptr: u32|
                  -> u32 {
                host_fd_write(caller, pid, fd, iovs_ptr, iovs_len, nwritten_ptr)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "proc_exit",
            move |caller: Caller<'_, Tier1HostState>, code: u32| -> Result<(), Error> {
                host_proc_exit(caller, pid, code)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;

    // Phase-1b cap-management host fns. proc_id is captured by each
    // closure so each Tier-1 instance touches its own CSpace.
    use crate::cap::{
        cap_copy_impl, cap_delete_impl, cap_lookup_impl, cap_mint_impl, cap_register_impl,
        cap_revoke_impl, cap_unregister_impl, ring_setup_impl, ring_submit_impl,
    };
    linker
        .func_wrap(
            "wari",
            "cap_mint",
            move |_: Caller<'_, Tier1HostState>, ps: u32, ts: u32, r: u32, b: u32| -> i32 {
                cap_mint_impl(pid, ps, ts, r, b)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "cap_copy",
            move |_: Caller<'_, Tier1HostState>, src: u32, tgt: u32| -> i32 {
                cap_copy_impl(pid, src, tgt)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "cap_revoke",
            move |_: Caller<'_, Tier1HostState>, slot: u32| -> i32 { cap_revoke_impl(pid, slot) },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "cap_delete",
            move |_: Caller<'_, Tier1HostState>, slot: u32| -> i32 { cap_delete_impl(pid, slot) },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "cap_lookup",
            move |mut caller: Caller<'_, Tier1HostState>, slot: u32, out_buf: u32| -> i32 {
                cap_lookup_impl(&mut caller, pid, slot, out_buf)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    // Cap-fastpath register/unregister (PR cap-fastpath-1).
    linker
        .func_wrap(
            "wari",
            "cap_register",
            move |_: Caller<'_, Tier1HostState>, cspace_slot: u32| -> i32 {
                cap_register_impl(pid, cspace_slot)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "cap_unregister",
            move |_: Caller<'_, Tier1HostState>, reg_idx: u32| -> i32 {
                cap_unregister_impl(pid, reg_idx)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    // Cap-fastpath submission ring (PR-2b).
    linker
        .func_wrap(
            "wari",
            "ring_setup",
            move |_: Caller<'_, Tier1HostState>, sq: u32, cq: u32, entries: u32| -> i32 {
                ring_setup_impl(pid, sq, cq, entries)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "ring_submit",
            move |mut caller: Caller<'_, Tier1HostState>, n: u32| -> i32 {
                ring_submit_impl(&mut caller, pid, n)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;

    // PR Net-6b — Tier-1-facing socket API. Both fns dispatch to
    // crate::cap::syscall, which validates the caller's Net cap
    // at SLOT_NET, calls into the Tier-2 net driver, and mints/
    // revokes Socket caps in the caller's CSpace.
    use crate::cap::{
        net_socket_bind_impl, net_socket_close_impl, net_socket_create_impl,
        net_socket_listen_impl, net_socket_send_canned_impl,
    };
    linker
        .func_wrap(
            "wari",
            "net_socket_create",
            move |_: Caller<'_, Tier1HostState>, proto: u32, slot_for_cap: u32| -> i32 {
                net_socket_create_impl(pid, proto, slot_for_cap)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "net_socket_close",
            move |_: Caller<'_, Tier1HostState>, slot: u32| -> i32 {
                net_socket_close_impl(pid, slot)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    // PR Net-6c — bind / listen registrations. Previously disabled
    // because of a Tier-1-instantiate hang observed in build 58
    // (driver-side bind/listen exports + kernel-side typed-func
    // resolution worked fine even then — the boot self-test passed,
    // see kmain). Re-enabled at build 123: the hang does not
    // reproduce, almost certainly closed out by the Net-5b/Net-6b
    // stack that landed between then and now. If a future build
    // re-introduces the symptom, the suspect is anything that
    // touches `Linker::func_wrap` for Net cap-gated host fns; the
    // first thing to check is whether the cap pool / Socket pool
    // initialization order changed.
    linker
        .func_wrap(
            "wari",
            "net_socket_bind",
            move |_: Caller<'_, Tier1HostState>, slot: u32, ip_be: u32, port: u32| -> i32 {
                net_socket_bind_impl(pid, slot, ip_be, port)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "net_socket_listen",
            move |_: Caller<'_, Tier1HostState>, slot: u32, backlog: u32| -> i32 {
                net_socket_listen_impl(pid, slot, backlog)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;

    // Phase-1c HTTP demo — accept + canned-send. Same single u32
    // slot arg as net_socket_close. Accept drives one smoltcp poll
    // before reading socket state and, with no client yet, suspends
    // the tenant until the scheduler's network service sees the
    // socket connect or the window expire (runtime::net_wait); the
    // fallible signature carries that yield (Err(IpcBlock)). The
    // send_canned impl drives one poll after queuing the reply so
    // the segment leaves the device on the same kernel hop.
    linker
        .func_wrap(
            "wari",
            "net_socket_accept",
            move |_: Caller<'_, Tier1HostState>, slot: u32| -> Result<i32, Error> {
                crate::runtime::net_wait::accept(pid, slot)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "net_socket_send_canned",
            move |_: Caller<'_, Tier1HostState>, slot: u32| -> i32 {
                net_socket_send_canned_impl(pid, slot)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;

    // Option B brick 3b — synchronous IPC over Endpoint caps.
    // Each fn takes (endpoint cap slot, linmem offset of a 40-byte
    // message buffer — wari_abi::net::IPC_MSG_BYTES) and returns 0
    // or a negative errno. `recv`/`call` (and a queued `send`) may
    // suspend the tenant via the tier1_pool yield protocol
    // (Err(IpcBlock)); the closures' fallible signatures are what
    // carry that yield out to wasmi's resumable machinery.
    linker
        .func_wrap(
            "wari",
            "ipc_send",
            move |mut caller: Caller<'_, Tier1HostState>,
                  slot: u32,
                  msg_ptr: u32|
                  -> Result<i32, Error> {
                crate::ipc::ipc_send_impl(&mut caller, pid, slot, msg_ptr)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "ipc_recv",
            move |mut caller: Caller<'_, Tier1HostState>,
                  slot: u32,
                  msg_ptr: u32|
                  -> Result<i32, Error> {
                crate::ipc::ipc_recv_impl(&mut caller, pid, slot, msg_ptr)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "ipc_call",
            move |mut caller: Caller<'_, Tier1HostState>,
                  slot: u32,
                  msg_ptr: u32|
                  -> Result<i32, Error> {
                crate::ipc::ipc_call_impl(&mut caller, pid, slot, msg_ptr)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    linker
        .func_wrap(
            "wari",
            "ipc_reply",
            move |mut caller: Caller<'_, Tier1HostState>,
                  slot: u32,
                  msg_ptr: u32|
                  -> Result<i32, Error> {
                crate::ipc::ipc_reply_impl(&mut caller, pid, slot, msg_ptr)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;
    // Identity probe for role-splitting demos: which proc am I?
    // Deliberately minimal — returns the proc_id the kernel already
    // baked into this instance's host-fn closures; no new authority.
    linker
        .func_wrap(
            "wari",
            "proc_self",
            move |_: Caller<'_, Tier1HostState>| -> i32 { pid as i32 },
        )
        .map_err(|_| KernelError::BadWasm)?;

    // event_read — the guard agent's read path into the audit stream.
    //
    // Gated on an `EventLog` READ cap at SLOT_EVENTLOG: a generic
    // dynamic tenant does NOT hold one (it gets only stdout+exit), so
    // this host fn is invisible to everything but a guard the
    // Supervisor deliberately granted. The read is observation only —
    // there is no event_write, and nothing about the ring's contents
    // can be altered through this surface.
    //
    // BLOCKING: when the stream is caught up, `event_read_impl` yields
    // `Err(host(IpcBlock))` instead of returning — the guard suspends
    // at zero CPU until the next `emit` wakes it. Registered with a
    // `Result<i32, Error>` signature so wasmi carries the yield, the
    // same shape as the IPC host fns above.
    linker
        .func_wrap(
            "wari",
            "event_read",
            move |mut caller: Caller<'_, Tier1HostState>,
                  cursor_lo: u32,
                  cursor_hi: u32,
                  out_ptr: u32|
                  -> Result<i32, Error> {
                event_read_impl(&mut caller, pid, cursor_lo, cursor_hi, out_ptr)
            },
        )
        .map_err(|_| KernelError::BadWasm)?;

    Ok(())
}

/// Slot in a guard's CSpace holding its `EventLog` cap. Re-exported
/// from `cap::boot` so the grant site and this check site share ONE
/// definition and cannot drift.
pub use crate::cap::boot::SLOT_EVENTLOG;

/// `wari::event_read(cursor_lo, cursor_hi, out_ptr) -> i32`.
///
/// Reconstructs the u64 cursor, checks the caller holds an
/// `EventLog` READ cap, and — when a record is available — writes a
/// 16-byte `wari_events::Event` (little-endian, `repr(C)`) into the
/// caller's linear memory at `out_ptr`.
///
/// # Returns
/// - `0`  a record was written; advance the cursor to `event.seq + 1`.
/// - `1`  up to date; nothing written.
/// - `2`  lagged; the oldest surviving record was written — the gap
///   is `event.seq - your_cursor`.
/// - `E_PERM` (-1)  no `EventLog` cap.
/// - `E_NOMEM` (-3) linear memory export missing or `out_ptr` OOB, or
///   up to date with no room in the kernel heap to block (PM-115).
fn event_read_impl(
    caller: &mut Caller<'_, Tier1HostState>,
    pid: u8,
    cursor_lo: u32,
    cursor_hi: u32,
    out_ptr: u32,
) -> Result<i32, Error> {
    use crate::cap::{check_cap, ObjectKind, CAP_RIGHT_READ};
    use crate::runtime::events::{read_at, register_waiter, ReadResult};

    // `wari::` errno convention: negative on failure, distinct from
    // the positive status codes 0/1/2. `Ok(rc)` returns to the guard;
    // `Err(host(IpcBlock))` suspends it.
    const E_PERM: i32 = -1;
    const E_FAULT: i32 = -3;

    if check_cap(pid, SLOT_EVENTLOG, ObjectKind::EventLog, CAP_RIGHT_READ).is_err() {
        return Ok(E_PERM);
    }
    let cursor = ((cursor_hi as u64) << 32) | (cursor_lo as u64);
    let event = match read_at(cursor) {
        ReadResult::UpToDate => {
            // Caught up: block until `emit` wakes us, rather than
            // spin. Register in the ring waiter set THEN suspend.
            //
            // `register_waiter` cannot return `false`: the set is
            // sized to `MAX_PROCS`, so there is always room (see
            // `events::MAX_RING_WAITERS`). The `Ok(1)` arm is a
            // fail-safe for a future where that ceased to hold — it
            // degrades to a poll rather than sleeping unwakeably.
            // Because `Engine::default` runs without fuel, that poll
            // would busy-spin, which is exactly why the set is sized
            // so the arm is unreachable.
            // No room in the kernel heap for the suspension: an error,
            // not a block (PM-115).
            if !crate::runtime::heap::room_to_suspend() {
                return Ok(crate::cap::syscall::E_NOMEM);
            }
            if register_waiter(pid) {
                return Err(block_on_event_ring(pid));
            }
            return Ok(1);
        }
        ReadResult::Record(e) => e,
        ReadResult::Lagged(e) => {
            return Ok(write_event(caller, out_ptr, &e).map_or(E_FAULT, |_| 2));
        }
    };
    Ok(write_event(caller, out_ptr, &event).map_or(E_FAULT, |_| 0))
}

/// Mark `pid` blocked on the audit stream and produce the yield error.
///
/// Mirrors `ipc::block_and_yield`, minus the message plumbing: an
/// event waiter delivers no message, so `msg_buf` is deliberately left
/// at `NO_MSG_BUF` — the resume path's `flush_msg_to_linmem` is then a
/// no-op for it, and only the ring's `set_resume_value` feeds the
/// return value back. `ep_idx` is the reserved sentinel so the
/// endpoint-revoke sweep never matches this waiter.
fn block_on_event_ring(pid: u8) -> Error {
    use crate::runtime::tier1_pool::IpcBlock;
    /// Not a real endpoint index — event waits are queued in
    /// `runtime::events`, never on an Endpoint.
    const EVENT_WAIT_SENTINEL: u8 = u8::MAX;
    let table = crate::sched::processes();
    if let Some(p) = table[pid as usize].as_mut() {
        p.block(wari_ipc::BlockReason::EventWait, EVENT_WAIT_SENTINEL);
    }
    Error::host(IpcBlock)
}

/// Serialize a 16-byte `Event` into the caller's linmem at `off`.
/// `repr(C)`, little-endian, layout matches `wari_events::Event` and
/// is decoded by the guard with that same crate (INV-24).
fn write_event(
    caller: &mut Caller<'_, Tier1HostState>,
    off: u32,
    e: &wari_events::Event,
) -> Result<(), ()> {
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&e.seq.to_le_bytes());
    buf[8..10].copy_from_slice(&e.kind.to_le_bytes());
    buf[10..12].copy_from_slice(&e.a.to_le_bytes());
    buf[12..16].copy_from_slice(&e.b.to_le_bytes());
    let memory = caller
        .get_export("memory")
        .and_then(|ex| ex.into_memory())
        .ok_or(())?;
    memory.write(caller, off as usize, &buf).map_err(|_| ())
}

/// Size of a WASI Preview 1 `iovec` in linear memory: two `u32`s.
const IOVEC_SIZE: usize = 8;

/// Maximum byte count Phase-0 will marshal in a single `fd_write` call.
///
/// Bounded so the on-stack scratch buffer in `host_fd_write` is small
/// and known. The hello string is 16 bytes; this leaves headroom for
/// short messages without needing the heap (R2: no allocation in
/// host-fn dispatch).
const FD_WRITE_MAX: usize = 256;

/// `wasi_snapshot_preview1::fd_write(fd, iovs_ptr, iovs_len, nwritten_ptr) -> errno`.
///
/// Phase 0 semantics:
///   - Validate `caps.stdout` — `EPERM` if denied.
///   - Validate `fd == 1` — `EBADF` for any other fd.
///   - Read the first iovec from caller's linear memory at `iovs_ptr`
///     (8 bytes: `(buf, buf_len)` as little-endian `u32`s).
///   - Read up to `FD_WRITE_MAX` bytes from caller's lin-mem at `buf`.
///   - Push the bytes through the Tier-2 UART driver via
///     `tier2_uart::write` — `EIO` on driver failure.
///   - Write the byte count to caller's lin-mem at `nwritten_ptr`.
///   - Return `ESUCCESS` (0).
///
/// Any out-of-bounds linear-memory access on the caller side returns
/// `EFAULT` rather than panicking (R5).
fn host_fd_write(
    mut caller: Caller<'_, Tier1HostState>,
    proc_id: u8,
    fd: u32,
    iovs_ptr: u32,
    iovs_len: u32,
    nwritten_ptr: u32,
) -> u32 {
    // PR 3b cap-mediated gate: Tier-1 holds an Endpoint cap with
    // WRITE rights at slot 0 (the send side of uart_ipc_ep — the
    // shape of "stdout" in Phase 1b's cap model). With the
    // scheduler's multi-instance support, `proc_id` is passed in
    // by the closure so each Tier-1 instance consults its own
    // CSpace.
    use crate::cap::{check_cap, ObjectKind, CAP_RIGHT_WRITE};
    if check_cap(proc_id, 0, ObjectKind::Endpoint, CAP_RIGHT_WRITE).is_err() {
        return WASI_EPERM;
    }
    // Phase-0: only stdout (fd=1) is plumbed.
    if fd != 1 {
        return WASI_EBADF;
    }
    // No iovecs → trivially zero bytes; report success and zero count.
    if iovs_len == 0 {
        return write_nwritten(&mut caller, nwritten_ptr, 0);
    }

    // Resolve the caller's linear memory.
    let memory = match caller.get_export("memory").and_then(|e| e.into_memory()) {
        Some(m) => m,
        None => return WASI_EFAULT,
    };

    // Stage 1 — read the first iovec (single-iovec policy, see
    // module docstring).
    let mut iov_buf = [0u8; IOVEC_SIZE];
    if memory
        .read(&caller, iovs_ptr as usize, &mut iov_buf)
        .is_err()
    {
        return WASI_EFAULT;
    }
    let buf_offset = u32::from_le_bytes([iov_buf[0], iov_buf[1], iov_buf[2], iov_buf[3]]);
    let buf_len = u32::from_le_bytes([iov_buf[4], iov_buf[5], iov_buf[6], iov_buf[7]]);

    // Bound the byte count by the on-stack scratch (R2: no alloc in
    // host-fn dispatch). Truncate silently if the caller asked for
    // more — the byte count returned via `nwritten_ptr` reflects what
    // was actually written.
    let n = (buf_len as usize).min(FD_WRITE_MAX);
    let mut bytes = [0u8; FD_WRITE_MAX];
    if memory
        .read(&caller, buf_offset as usize, &mut bytes[..n])
        .is_err()
    {
        return WASI_EFAULT;
    }

    // Stage 2 — push through the Tier-2 UART driver.
    // SAFETY: INV-1 (single-hart) + INV-8 (post-init) + INV-14 (Tier-2
    // singleton). `kmain` orders `run_tier2_uart` before
    // `run_tier1_hello`, so by the time any Tier-1 host fn fires the
    // singleton is `Some(_)`.
    let written = match unsafe { tier2_uart::write(&bytes[..n]) } {
        Ok(w) => w,
        Err(_) => return WASI_EIO,
    };

    // Stage 3 — report the byte count back to the caller.
    write_nwritten(&mut caller, nwritten_ptr, written as u32)
}

/// Helper: write `count` to caller's linear memory at `nwritten_ptr`
/// (4 bytes, little-endian). Returns `WASI_ESUCCESS` on a clean write,
/// `WASI_EFAULT` if the address is OOB.
fn write_nwritten(caller: &mut Caller<'_, Tier1HostState>, nwritten_ptr: u32, count: u32) -> u32 {
    let memory = match caller.get_export("memory").and_then(|e| e.into_memory()) {
        Some(m) => m,
        None => return WASI_EFAULT,
    };
    let bytes = count.to_le_bytes();
    if memory
        .write(&mut *caller, nwritten_ptr as usize, &bytes)
        .is_err()
    {
        return WASI_EFAULT;
    }
    WASI_ESUCCESS
}

/// `wasi_snapshot_preview1::proc_exit(code) -> !`.
///
/// Returns `wasmi::Error::i32_exit(code as i32)` to trap the instance.
/// The kernel-side runner (`runtime::run_tier1_hello`) catches the
/// `Error` and inspects `i32_exit_status()` to obtain `code`.
///
/// Capability gate: requires `caps.exit`. A denied call still traps
/// with `i32_exit(-1)` so the module cannot continue executing without
/// the cap — the alternative (return normally) violates the WASI spec
/// "does not return" contract.
fn host_proc_exit(
    mut caller: Caller<'_, Tier1HostState>,
    proc_id: u8,
    code: u32,
) -> Result<(), Error> {
    // PR 3b cap-mediated gate: Tier-1 holds an Endpoint cap with
    // WRITE rights at slot 1 (the send side of kernel_exit_ep).
    // Without this cap the module cannot exit cleanly; we still
    // trap-with-(-1) since WASI requires `proc_exit` to not return.
    use crate::cap::{check_cap, ObjectKind, CAP_RIGHT_WRITE};
    if check_cap(proc_id, 1, ObjectKind::Endpoint, CAP_RIGHT_WRITE).is_err() {
        caller.data_mut().exit_code = Some(u32::MAX);
        return Err(Error::i32_exit(-1));
    }
    caller.data_mut().exit_code = Some(code);
    Err(Error::i32_exit(code as i32))
}
