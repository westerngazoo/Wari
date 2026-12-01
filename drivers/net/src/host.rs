// SPDX-License-Identifier: AGPL-3.0-only
//! Safe wrappers over the kernel host functions this driver imports.
//!
//! One concern: the `wari` import module. The `extern "C"` block is
//! private to this file; the rest of the driver calls the safe
//! `pub(crate) fn`s below, so an `unsafe` block elsewhere in the
//! driver is always about the driver's own memory (INV-32, INV-25),
//! never about a host call.
//!
//! ## Why these calls are sound (the shared argument)
//!
//! Every import is implemented in the kernel —
//! `kernel/src/runtime/host_fns.rs` (`register_net_host_fns`) and the
//! `kernel/src/cap/` functions it delegates to — and:
//!
//! 1. **validates every argument there** before acting: the `Net`
//!    capability at slot 0 of the driver's CSpace, then the
//!    import-specific range, ownership and ordering checks named in
//!    each wrapper's contract. A refused call does nothing and
//!    returns a negative errno (`E_PERM` = -1, `E_INVAL` = -2,
//!    `E_NOMEM` = -3, `E_AGAIN` = -4; `cap::syscall`).
//! 2. **never re-enters this driver** (INV-14): no host function given
//!    to a Tier-2 driver calls back into a Tier-2 export, so none of
//!    the driver's statics changes during a call (INV-32).
//! 3. **writes this driver's linear memory only where a contract says
//!    so**: `nic_dma_status` stores 4 bytes at the `&mut u32` it is
//!    given; `nic_attach_queue` and `nic_dma_set_buf` hand driver
//!    memory to the device (INV-25). Every other import touches no
//!    driver memory at all.
//!
//! The wasm type of each import is checked by wasmi against the
//! kernel's registration when the driver is instantiated; a mismatch
//! fails instantiation, so a running driver always has the signatures
//! declared here.
//!
//! ## Linear-memory offsets
//!
//! `nic_dma_status` takes a `&mut u32`, so the safe API cannot point
//! the kernel at arbitrary driver memory. `nic_attach_queue` and
//! `nic_dma_set_buf` still take raw offsets: their call sites pass
//! offsets of ring and buffer statics that the driver keeps accessing
//! through raw pointers while the device owns them, and the INV-25
//! self-checks pass deliberately bad offsets to prove the kernel
//! refuses them. Their precondition is documented on each wrapper.
//! The kernel confines either span to this module's linear memory, so
//! breaking the precondition can corrupt this driver (the INV-32
//! failure class), never the kernel or another tenant.

// The `wari` import module and the `link_name`s are what the signed
// manifest declares; the sign tool cross-checks each import against
// it. A plain `extern "C"` block would import from `env` and fail
// signing.
#[link(wasm_import_module = "wari")]
extern "C" {
    #[link_name = "net_mmio_write32"]
    fn wari_net_mmio_write32(addr: u32, val: u32) -> i32;

    #[link_name = "net_mmio_read32"]
    fn wari_net_mmio_read32(addr: u32) -> u32;

    #[link_name = "nic_set_mac"]
    fn wari_nic_set_mac(mac_low: u32, mac_high: u32) -> i32;

    #[link_name = "drv_log_u32"]
    fn wari_drv_log_u32(tag: u32, val: u32) -> i32;

    #[link_name = "drv_trace_u32"]
    fn wari_drv_trace_u32(tag: u32, val: u32) -> i32;

    #[allow(dead_code)]
    #[link_name = "notification_wait"]
    fn wari_notification_wait(slot: u32) -> i32;

    #[allow(dead_code)]
    #[link_name = "notification_ack"]
    fn wari_notification_ack(slot: u32) -> i32;

    #[link_name = "nic_attach_queue"]
    fn wari_nic_attach_queue(queue_idx: u32, avail_off: u32, used_off: u32, queue_size: u32)
        -> i32;

    #[link_name = "nic_queue_notify"]
    fn wari_nic_queue_notify(queue_idx: u32) -> i32;

    #[link_name = "nic_dma_set_buf"]
    fn wari_nic_dma_set_buf(ring: u32, idx: u32, buf_off: u32, len: u32) -> i32;

    #[link_name = "nic_dma_status"]
    fn wari_nic_dma_status(ring: u32, idx: u32, out_off: u32) -> i32;

    #[link_name = "nic_attach_ring"]
    fn wari_nic_attach_ring(ring: u32) -> i32;

    #[link_name = "nic_ring_kick"]
    fn wari_nic_ring_kick(ring: u32, idx: u32) -> i32;

    #[link_name = "nic_ring_rewind"]
    fn wari_nic_ring_rewind(ring: u32) -> i32;
}

/// Write `val` to the NIC-side register at absolute address `addr`.
///
/// Returns 0 after the write. Errors, with nothing written: `E_PERM`
/// without `Net + WRITE`; `E_INVAL` if `addr` is outside the board's
/// NIC windows, is a register that takes a DMA address (the kernel's
/// to program, INV-25), carries a value that would change the ring
/// layout, or would start/reset the engine out of order. The kernel
/// fences prior memory writes before the device write.
#[inline]
pub(crate) fn net_mmio_write32(addr: u32, val: u32) -> i32 {
    // SAFETY: INV-14, INV-25. `host_net_mmio_write32`
    // (kernel/src/runtime/host_fns.rs) checks the cap and every
    // `validate::is_net_mmio_*` / `is_dma_addr_register` rule above
    // before the device write, touches no driver memory and does not
    // re-enter this driver.
    unsafe { wari_net_mmio_write32(addr, val) }
}

/// Read the NIC-side register at absolute address `addr`.
///
/// Returns the register value, or `u32::MAX` without `Net + READ` or
/// if `addr` is outside the board's NIC windows. The sentinel is
/// indistinguishable from a register that reads all-ones; callers
/// that care interpret it per register.
#[inline]
pub(crate) fn net_mmio_read32(addr: u32) -> u32 {
    // SAFETY: INV-14. `host_net_mmio_read32`
    // (kernel/src/runtime/host_fns.rs) checks the cap and
    // `validate::is_net_mmio_access` before the read, touches no
    // driver memory and does not re-enter this driver.
    unsafe { wari_net_mmio_read32(addr) }
}

/// Tell the kernel the NIC is initialized and its MAC is
/// `mac_low` (bytes 0..4, little-endian) + `mac_high` (bytes 4..6).
///
/// Returns 0 and marks the driver's `Net` object initialized.
/// Errors: `E_PERM` without `Net + WRITE`; `E_INVAL` if the cap names
/// no `Net` pool entry.
#[inline]
pub(crate) fn nic_set_mac(mac_low: u32, mac_high: u32) -> i32 {
    // SAFETY: INV-14. `cap::syscall::nic_set_mac_impl`
    // (kernel/src/cap/syscall.rs) checks the cap and writes only the
    // kernel's `Net` pool entry; no driver memory, no re-entry.
    unsafe { wari_nic_set_mac(mac_low, mac_high) }
}

/// Print `[net:drv] tag=… val=…` on the kernel console. Always on:
/// use for boot-time milestones, not per frame.
///
/// Always returns 0.
#[inline]
pub(crate) fn drv_log_u32(tag: u32, val: u32) -> i32 {
    // SAFETY: INV-14. The `drv_log_u32` closure in
    // `register_net_host_fns` (kernel/src/runtime/host_fns.rs) only
    // formats two integers onto the kernel console (raw UART, never
    // the Tier-2 UART); every value is valid, no driver memory, no
    // re-entry.
    unsafe { wari_drv_log_u32(tag, val) }
}

/// Hot-path variant of [`drv_log_u32`]: same wire format, but the
/// kernel prints it only when built with `debug-kernel`, so it is
/// safe to call per frame.
///
/// Why it exists: on a production vf2 kernel an always-on
/// `drv_log_u32` line costs ~3.6 ms of blocking 115200-baud UART —
/// ~14 ms per received frame, an 11 ms ping-RTT floor and ring
/// overflow under broadcast bursts. See docs/diagnostic-tags.md.
///
/// Always returns 0.
// Its callers are the vf2 GMAC path; the qemu wasm keeps the import
// through `qemu_keep_imports` instead.
#[cfg_attr(feature = "qemu", allow(dead_code))]
#[inline]
pub(crate) fn drv_trace_u32(tag: u32, val: u32) -> i32 {
    // SAFETY: INV-14. The `drv_trace_u32` closure in
    // `register_net_host_fns` (kernel/src/runtime/host_fns.rs) only
    // formats two integers (or nothing, without `debug-kernel`); no
    // driver memory, no re-entry.
    unsafe { wari_drv_trace_u32(tag, val) }
}

/// Poll the Notification at CSpace `slot`: 0 if any signal bit is
/// set, `E_AGAIN` if none. Never blocks.
///
/// Errors: `E_INVAL` for a slot past the CSpace; `E_PERM` unless the
/// slot holds a Notification cap with READ.
#[allow(dead_code)] // No caller yet; kept so the import set stays declared in one place.
#[inline]
pub(crate) fn notification_wait(slot: u32) -> i32 {
    // SAFETY: INV-14. `cap::syscall::notification_wait_impl`
    // (kernel/src/cap/syscall.rs) bounds `slot`, checks the cap and
    // only reads the notification pool; no driver memory, no re-entry.
    unsafe { wari_notification_wait(slot) }
}

/// Clear every signal bit of the Notification at CSpace `slot`.
///
/// Returns 0. Errors as [`notification_wait`].
#[allow(dead_code)] // No caller yet; kept so the import set stays declared in one place.
#[inline]
pub(crate) fn notification_ack(slot: u32) -> i32 {
    // SAFETY: INV-14. `cap::syscall::notification_ack_impl`
    // (kernel/src/cap/syscall.rs) bounds `slot`, checks the cap and
    // only writes the kernel's notification pool; no driver memory,
    // no re-entry.
    unsafe { wari_notification_ack(slot) }
}

/// VirtIO: bind virtqueue `queue_idx` (0 = rx, 1 = tx) of
/// `queue_size` entries to the driver's available ring at linear-
/// memory offset `avail_off` and used ring at `used_off`. The kernel
/// supplies the descriptor table from its own memory (INV-25) and
/// writes the queue-config registers.
///
/// **Precondition** (not checked by the type system): both offsets
/// name ring storage this driver dedicates to the queue for as long
/// as it is live — the device reads the available ring and writes
/// the used ring by DMA from then on, so the driver touches them only
/// through raw pointers / volatile accesses, never a long-lived
/// reference.
///
/// Returns 0. Errors, with nothing claimed: `E_PERM` without
/// `Net + WRITE`; `E_INVAL` for a bad queue index, a size that is not
/// a power of two up to the kernel ring, a misaligned offset, a ring
/// (with its event field) that does not fit in linear memory, a queue
/// that is still ready, or a non-VirtIO board; `E_NOMEM` if this
/// module exports no memory.
#[inline]
pub(crate) fn nic_attach_queue(
    queue_idx: u32,
    avail_off: u32,
    used_off: u32,
    queue_size: u32,
) -> i32 {
    // SAFETY: INV-14, INV-25. `cap::syscall::nic_attach_queue_impl`
    // (kernel/src/cap/syscall.rs) checks the cap, the index, size,
    // alignment and that both rings lie inside this module's linear
    // memory before programming the device; it writes no driver
    // memory itself and does not re-enter this driver. What the
    // device later does to the rings is the precondition above.
    unsafe { wari_nic_attach_queue(queue_idx, avail_off, used_off, queue_size) }
}

/// VirtIO: ring the device's `QueueNotify` for `queue_idx` (0 = rx,
/// 1 = tx) after updating its available ring. The kernel orders
/// earlier memory writes before the doorbell.
///
/// Returns 0. Errors: `E_PERM` without `Net + WRITE`; `E_INVAL` for a
/// queue index above 1 or a non-VirtIO board.
#[inline]
pub(crate) fn nic_queue_notify(queue_idx: u32) -> i32 {
    // SAFETY: INV-14, INV-25. `cap::syscall::nic_queue_notify_impl`
    // (kernel/src/cap/syscall.rs) checks the cap and the index and
    // writes only the device register; no driver memory, no re-entry.
    unsafe { wari_nic_queue_notify(queue_idx) }
}

/// Aim descriptor `idx` of ring `ring` (0 = rx, 1 = tx) at
/// `[buf_off, buf_off + len)` of this module's linear memory and hand
/// it to the device. The kernel forms and stores the whole descriptor
/// in its own table (ADR-002 step 1, INV-25).
///
/// **Precondition** (not checked by the type system): the span is a
/// buffer this driver owns and does not otherwise use until it sees
/// the device give the descriptor back (used ring / OWN clear) — the
/// device reads it (tx) or writes it (rx) by DMA in the meantime.
///
/// Returns 0. Errors, with nothing written: `E_PERM` without
/// `Net + WRITE`; `E_INVAL` if the ring is not attached by this
/// driver, `idx` is past its end, the span is not inside linear
/// memory, a VirtIO re-aim could pair old and new halves outside it,
/// or (GMAC) the descriptor is still device-owned, an rx span is not
/// exactly `RBSZ` on a bus-width boundary, or a tx length does not
/// fit; `E_NOMEM` if this module exports no memory.
#[inline]
pub(crate) fn nic_dma_set_buf(ring: u32, idx: u32, buf_off: u32, len: u32) -> i32 {
    // SAFETY: INV-14, INV-25. `cap::dma::nic_dma_set_buf_impl`
    // (kernel/src/cap/dma.rs) checks the cap, ring ownership, index
    // and `span_in_linmem` before writing a kernel-owned descriptor;
    // it writes no driver memory itself and does not re-enter this
    // driver. What the device later does to the span is the
    // precondition above.
    unsafe { wari_nic_dma_set_buf(ring, idx, buf_off, len) }
}

/// GMAC: store the status word (`RDES3` / `TDES3`) of descriptor
/// `idx` of ring `ring` in `*out`.
///
/// Returns 0 with `*out` written; the kernel fences so the status is
/// read before anything the driver reads next. Errors, with `*out`
/// untouched: `E_PERM` without `Net + READ`; `E_INVAL` on a board
/// without a DWMAC4 NIC or for a ring / index this driver does not
/// hold; `E_NOMEM` if this module exports no memory.
#[inline]
pub(crate) fn nic_dma_status(ring: u32, idx: u32, out: &mut u32) -> i32 {
    // On wasm32 a pointer is the linear-memory offset.
    let out_off = core::ptr::from_mut(out) as u32;
    // SAFETY: INV-14, INV-25. `cap::dma::nic_dma_status_impl`
    // (kernel/src/cap/dma.rs) checks the cap, the board, ring
    // ownership and that `out_off..out_off + 4` is inside linear
    // memory, then writes exactly those 4 bytes — the `u32` behind
    // `out`, which this call borrows exclusively — and does not
    // re-enter this driver.
    unsafe { wari_nic_dma_status(ring, idx, out_off) }
}

/// GMAC: have the kernel claim ring `ring` (0 = rx, 1 = tx; 16
/// cleared descriptors in its own memory) and point the stopped
/// channel at it.
///
/// Returns 0. Errors: `E_PERM` without `Net + WRITE`; `E_INVAL` on a
/// board without a DWMAC4 NIC, for an unknown ring, a ring already
/// claimed, or a running channel.
#[inline]
pub(crate) fn nic_attach_ring(ring: u32) -> i32 {
    // SAFETY: INV-14, INV-25. `cap::dwmac::nic_attach_ring_impl`
    // (kernel/src/cap/dwmac.rs) checks the cap, the board, the ring id
    // and that it is unclaimed and stopped; it writes only kernel
    // memory and device registers, never driver memory, and does not
    // re-enter this driver.
    unsafe { wari_nic_attach_ring(ring) }
}

/// GMAC: set ring `ring`'s tail pointer to descriptor `idx`
/// (`idx == 16` = end of the ring), ordered after every earlier
/// descriptor store.
///
/// Returns 0. Errors: `E_PERM` without `Net + WRITE`; `E_INVAL` on a
/// board without a DWMAC4 NIC, for a ring this driver does not hold,
/// or `idx > 16`.
#[inline]
pub(crate) fn nic_ring_kick(ring: u32, idx: u32) -> i32 {
    // SAFETY: INV-14, INV-25. `cap::dwmac::nic_ring_kick_impl`
    // (kernel/src/cap/dwmac.rs) checks the cap, ring ownership and
    // `dwmac_tail_offset` before the tail write; no driver memory, no
    // re-entry.
    unsafe { wari_nic_ring_kick(ring, idx) }
}

/// GMAC: re-point ring `ring`'s stopped channel at the head of its
/// ring (receive-wedge recovery).
///
/// Returns 0. Errors: `E_PERM` without `Net + WRITE`; `E_INVAL` on a
/// board without a DWMAC4 NIC, for a ring this driver does not hold,
/// or while the channel's start bit is set.
#[inline]
pub(crate) fn nic_ring_rewind(ring: u32) -> i32 {
    // SAFETY: INV-14, INV-25. `cap::dwmac::nic_ring_rewind_impl`
    // (kernel/src/cap/dwmac.rs) checks the cap, ring ownership and
    // that the channel is stopped before reprogramming it; no driver
    // memory, no re-entry.
    unsafe { wari_nic_ring_rewind(ring) }
}

// ── Import pins ──────────────────────────────────────────────────
//
// Both platform wasms must request the same import set, because the
// manifest declares it and the sign tool checks it in both
// directions. LTO drops an import nothing calls, so each platform
// pins the imports it has no live call site for with a `#[used]`
// function-pointer static. The pointer keeps the import; nobody
// invokes it (some have kernel side effects — `nic_set_mac` marks the
// driver initialized).

/// Imports the VirtIO path uses that the GMAC path may not call.
/// `drv_trace_u32`'s per-frame call sites are gated behind
/// `net-diag`, so a release vf2 build needs its pin too.
#[cfg(feature = "vf2")]
mod vf2_keep_imports {
    use super::*;
    #[used]
    static A: unsafe extern "C" fn(u32, u32) -> i32 = wari_net_mmio_write32;
    #[used]
    static B: unsafe extern "C" fn(u32) -> u32 = wari_net_mmio_read32;
    #[used]
    static C: unsafe extern "C" fn(u32, u32) -> i32 = wari_nic_set_mac;
    #[used]
    static D: unsafe extern "C" fn(u32, u32, u32, u32) -> i32 = wari_nic_attach_queue;
    #[used]
    static E: unsafe extern "C" fn(u32) -> i32 = wari_nic_queue_notify;
    #[used]
    static G: unsafe extern "C" fn(u32, u32) -> i32 = wari_drv_trace_u32;
}

/// The per-frame trace call sites live in the vf2-only GMAC module, so
/// the QEMU wasm pins `drv_trace_u32`. (The DWMAC4 ring operations
/// need no pin: the INV-25 self-check in `init_virtio` calls all four,
/// expecting refusals.)
#[cfg(feature = "qemu")]
mod qemu_keep_imports {
    use super::*;
    #[used]
    static G: unsafe extern "C" fn(u32, u32) -> i32 = wari_drv_trace_u32;
}
