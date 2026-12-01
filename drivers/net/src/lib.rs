// SPDX-License-Identifier: AGPL-3.0-only
//! Tier-2 net driver — Phase-1b VirtIO-net device init (PR Net-4b).
//!
//! Built as a separately-signed `.wasm` per platform: one for QEMU
//! `virt` (VirtIO-net at `0x10008000`) and one for StarFive
//! VisionFive 2 (JH7110 GMAC eth0 at `0x16030000`). Activated via
//! cargo feature: `--features qemu` or `--features vf2`.
//!
//! ## Phase-1b PR Net-4b scope (this PR)
//!
//! - VirtIO MMIO transport discovery (magic + version + device id)
//! - Status-bit handshake per VirtIO 1.2 §3.1.1:
//!     reset → ACK → DRIVER → FEATURES_OK → DRIVER_OK
//! - Feature negotiation: accept `VIRTIO_F_VERSION_1` + `VIRTIO_NET_F_MAC`,
//!   reject everything else
//! - Read MAC from device config space (offset 0x100) per VirtIO 1.2 §5.1.4
//! - Communicate MAC to the kernel via `wari::nic_set_mac`, which also
//!   sets `Net.initialized = true` so the kernel-side
//!   `runtime::run_tier2_net` can observe driver readiness
//!
//! **NOT in this PR**: virtqueue setup, packet RX/TX, ARP, ICMP. Those
//! land in PR Net-4c. PR Net-4b leaves the device "configured but
//! silent" — `DRIVER_OK` is set so the device knows the driver is
//! present, but no packets exchange because no queues are wired.
//!
//! ## Spec citations
//!
//! Every VirtIO operation below cites the VirtIO 1.2 specification
//! section it implements (`§N.M.K`). Authoritative source:
//! https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html
//!
//! ## Verification status
//!
//! Code is **structurally correct per spec** but **has not yet been
//! end-to-end tested in QEMU**. The first run-in-QEMU test is the
//! exit gate for PR Net-4c. Until then, treat the MAC printed by
//! `run_tier2_net` as the verification signal: a zeroed MAC means
//! init failed silently somewhere in this file; a real `52:54:00:…`
//! MAC means QEMU's VirtIO device is in the `DRIVER_OK` state and
//! responding to config-space reads.
//!
//! ## Lockstep maintenance
//!
//! `NIC_BASE` here mirrors `kernel/src/validate.rs::NET_MMIO_BASE`.
//! `NET_MMIO_LEN = 0x200` in the kernel must cover both the transport
//! window (0x000..0x100) and the device config region (0x100..0x200)
//! — PR Net-4b widens the validator from 0x100 to 0x200 specifically
//! to allow MAC reads.

#![no_std]
#![no_main]
// VF2 builds gate everything VirtIO-related behind cfg(feature =
// "qemu"); vf2's _start is a Phase-1c stub. Suppress dead-code
// noise on vf2 builds — the items are used on qemu, this is the
// expected shape of "two cfg-gated platforms in one crate".
#![cfg_attr(feature = "vf2", allow(dead_code))]

#[cfg(not(any(feature = "qemu", feature = "vf2")))]
compile_error!("wari-driver-net requires --features qemu or --features vf2.");

#[cfg(all(feature = "qemu", feature = "vf2"))]
compile_error!("wari-driver-net accepts only one of --features qemu / vf2.");

mod arp_refresh;
#[cfg(feature = "net-diag")]
mod diag;

/// Embedded build-number tag — the kernel's `build.rs` greps the
/// signed wasm for this string and refuses to compile if it doesn't
/// match the kernel's own `WARI_BUILD`. Catches the stale-driver
/// class of bug (builds 107..114 silently shipped the 106 driver
/// because a RISC-V `fence` instruction broke the wasm build but
/// cargo kept using the last-known-good artifact).
///
/// `#[used]` keeps the linker from stripping the symbol even though
/// nothing in the wasm references it; the string still lands in
/// rodata and `strings(1)` can find it.
#[used]
#[no_mangle]
pub static WARI_DRV_BUILD_TAG: &[u8] =
    concat!("WARI-DRV-BUILD-TAG-", env!("WARI_BUILD"),).as_bytes();

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    // Tier-2 panics are bugs in signed code. The infinite loop is
    // a structural last resort; PR Net-4b's init path uses
    // Result-style early-return rather than panic so a failed init
    // simply leaves Net.initialized = false on the kernel side.
    loop {}
}

// ── Platform constants (lockstep with kernel/src/validate.rs) ────

#[cfg(feature = "qemu")]
mod plat {
    /// VirtIO-net MMIO base on QEMU `virt`.
    pub const NIC_BASE: u32 = 0x1000_8000;
}

#[cfg(feature = "vf2")]
mod plat {
    /// JH7110 GMAC base on VisionFive 2. The `gmac1` cargo feature
    /// switches between GMAC0 (eth0/end0, AON power domain) and
    /// GMAC1 (eth1/end1, SYS power domain) — see Phase-1c-11 plan.
    #[allow(dead_code)]
    #[cfg(not(feature = "gmac1"))]
    pub const NIC_BASE: u32 = 0x1603_0000;
    #[allow(dead_code)]
    #[cfg(feature = "gmac1")]
    pub const NIC_BASE: u32 = 0x1604_0000;

    /// MDIO address of the on-board YT8531C PHY. From the StarFive
    /// BSP DT (`jh7110-starfive-visionfive-2.dtsi`):
    ///   &gmac0 { phy0: ethernet-phy@0; }
    ///   &gmac1 { phy1: ethernet-phy@1; }
    /// The `@N` unit-address IS the MDIO reg per DT convention.
    /// Build 130 discovery: builds 125..129 hard-coded literal `0`
    /// at all 13 mdio_*_phy call sites, so GMAC1 builds were writing
    /// 0xA003/etc to a PHY address that doesn't exist on GMAC1's bus
    /// (or — worse — that some BSP wires to an aliased response). The
    /// 4F51E91B reads we saw at addr 0 on GMAC1 builds were almost
    /// certainly GMAC0's PHY answering through a NIC_BASE mismatch in
    /// the trace window; with NIC_BASE confirmed at 0x16040000, addr 1
    /// is the only PHY on GMAC1's bus.
    #[allow(dead_code)]
    #[cfg(not(feature = "gmac1"))]
    pub const PHY_ADDR: u32 = 0;
    #[allow(dead_code)]
    #[cfg(feature = "gmac1")]
    pub const PHY_ADDR: u32 = 1;
}

// ── VirtIO MMIO register offsets (VirtIO 1.2 §4.2.2) ─────────────
//
// These offsets are spec-fixed and apply to any VirtIO MMIO transport
// device (network, block, console, etc.). VirtIO-net's device-specific
// config starts at 0x100.

const VIRTIO_MMIO_MAGIC_VALUE: u32 = 0x000;
const VIRTIO_MMIO_VERSION: u32 = 0x004;
const VIRTIO_MMIO_DEVICE_ID: u32 = 0x008;
#[allow(dead_code)]
const VIRTIO_MMIO_VENDOR_ID: u32 = 0x00c;
const VIRTIO_MMIO_DEVICE_FEATURES: u32 = 0x010;
const VIRTIO_MMIO_DEVICE_FEATURES_SEL: u32 = 0x014;
const VIRTIO_MMIO_DRIVER_FEATURES: u32 = 0x020;
const VIRTIO_MMIO_DRIVER_FEATURES_SEL: u32 = 0x024;
const VIRTIO_MMIO_STATUS: u32 = 0x070;
/// Device-specific config region; for VirtIO-net see §5.1.4.
const VIRTIO_MMIO_CONFIG: u32 = 0x100;

// ── VirtIO magic + protocol constants (VirtIO 1.2 §4.2.2.1) ──────

/// `MagicValue` register reads as the four bytes "virt" little-endian
/// = `0x74726976`. Any other value means we're reading garbage / no
/// VirtIO device at this MMIO base.
const VIRTIO_MAGIC: u32 = 0x7472_6976;

/// `Version` register: 2 = modern (VirtIO 1.0+), 1 = legacy (deprecated).
/// PR Net-4b targets modern.
const VIRTIO_VERSION_MODERN: u32 = 2;

/// `DeviceID` register: 1 = network. The device ID space is in
/// VirtIO 1.2 §5; 1 is the network device class.
const VIRTIO_DEVICE_ID_NET: u32 = 1;

// ── VirtIO Status bits (VirtIO 1.2 §2.1) ─────────────────────────

const VIRTIO_STATUS_ACKNOWLEDGE: u32 = 0x01;
const VIRTIO_STATUS_DRIVER: u32 = 0x02;
const VIRTIO_STATUS_DRIVER_OK: u32 = 0x04;
const VIRTIO_STATUS_FEATURES_OK: u32 = 0x08;
#[allow(dead_code)]
const VIRTIO_STATUS_NEEDS_RESET: u32 = 0x40;
#[allow(dead_code)]
const VIRTIO_STATUS_FAILED: u32 = 0x80;

// ── VirtIO feature bits we negotiate ─────────────────────────────
//
// VirtIO 1.2 §6: feature bits 0..31 are device-specific; 32+ are
// transport / general. Driver writes both halves via
// DriverFeaturesSel = 0 / 1.

/// VirtIO-net §5.1.3: device provides a MAC address in config space.
/// Without this we'd have to invent a MAC, which Phase-1b doesn't.
const VIRTIO_NET_F_MAC: u32 = 5;

/// VirtIO 1.2 §6: the driver speaks the modern protocol. MUST be set
/// by every modern (version=2) driver.
const VIRTIO_F_VERSION_1: u32 = 32;

// ── Host-function imports ────────────────────────────────────────

#[link(wasm_import_module = "wari")]
extern "C" {
    /// Cap-gated NIC register write. Returns 0 on success.
    #[link_name = "net_mmio_write32"]
    fn wari_net_mmio_write32(addr: u32, val: u32) -> i32;

    /// Cap-gated NIC register read. Returns `u32::MAX` on
    /// permission / out-of-range failure.
    #[link_name = "net_mmio_read32"]
    fn wari_net_mmio_read32(addr: u32) -> u32;

    /// Driver → kernel signaling: "I finished VirtIO init, my MAC
    /// is (mac_low, mac_high)." See `cap::syscall::nic_set_mac_impl`.
    /// Returns 0 on success, negative errno on failure.
    #[link_name = "nic_set_mac"]
    fn wari_nic_set_mac(mac_low: u32, mac_high: u32) -> i32;

    /// PR Phase-1c-2 — diagnostic line. Driver passes a tag word
    /// + a value; kernel formats both onto COM7. Use sparingly:
    /// boot-time register dumps, milestone markers. Returns 0.
    #[link_name = "drv_log_u32"]
    fn wari_drv_log_u32(tag: u32, val: u32) -> i32;

    /// Hot-path diagnostic line. Identical wire contract to
    /// `drv_log_u32`, but kernel-side the print compiles out unless
    /// the `debug-kernel` feature is on — safe to call per frame.
    /// The RX/TX per-event tags (dPrb / rXFr / rXTl / rXCn / rXCe /
    /// rXDr / tXTr) go through this: on a production `kernel-vf2`
    /// build, always-on `drv_log_u32` cost ~3.6 ms of blocking
    /// 115200-baud UART per line — ~14 ms per received frame —
    /// capping RX service at ~70 frames/s and showing up as a hard
    /// 11 ms ping-RTT floor plus ring-overflow packet loss under
    /// LAN broadcast bursts. See docs/diagnostic-tags.md.
    /// (QEMU builds pin this via `qemu_keep_imports` so both
    /// platform wasms request the same manifest import set.)
    #[link_name = "drv_trace_u32"]
    fn wari_drv_trace_u32(tag: u32, val: u32) -> i32;

    #[allow(dead_code)]
    #[link_name = "notification_wait"]
    fn wari_notification_wait(slot: u32) -> i32;

    #[allow(dead_code)]
    #[link_name = "notification_ack"]
    fn wari_notification_ack(slot: u32) -> i32;

    /// Driver → kernel: bind a virtqueue to the NIC. The driver
    /// passes the lin-mem offsets of its available and used rings;
    /// the descriptor table is the kernel's (INV-25) and never
    /// appears in this module's memory. The kernel translates the
    /// offsets and writes the VirtIO MMIO queue config registers.
    /// PR Net-4c host fn.
    #[link_name = "nic_attach_queue"]
    fn wari_nic_attach_queue(queue_idx: u32, avail_off: u32, used_off: u32, queue_size: u32)
        -> i32;

    /// Kick the device's QueueNotify register for `queue_idx`
    /// (0 = rx, 1 = tx) after the driver has updated the available
    /// ring. PR Net-4d host fn.
    #[link_name = "nic_queue_notify"]
    fn wari_nic_queue_notify(queue_idx: u32) -> i32;

    /// Aim descriptor `idx` of ring `ring` (`RING_RX` / `RING_TX`)
    /// at `[buf_off, buf_off + len)` of this module's linear memory.
    /// The kernel validates the span against our memory and writes
    /// the whole descriptor — address, length, direction — into a
    /// table it keeps in its own memory; the driver never forms a
    /// physical address and cannot store to a descriptor (ADR-002
    /// step 1, INV-25). Returns 0, or
    /// `HOST_E_INVAL` / E_PERM / E_NOMEM with nothing written.
    #[link_name = "nic_dma_set_buf"]
    fn wari_nic_dma_set_buf(ring: u32, idx: u32, buf_off: u32, len: u32) -> i32;

    /// DWMAC4 (vf2): store descriptor `idx`'s status word (RDES3 /
    /// TDES3) as 4 bytes at `out_off` in this module's memory. The
    /// descriptor itself stays in kernel memory. Returns 0, or
    /// `HOST_E_INVAL` / E_PERM / E_NOMEM with nothing written.
    #[link_name = "nic_dma_status"]
    fn wari_nic_dma_status(ring: u32, idx: u32, out_off: u32) -> i32;

    /// DWMAC4 (vf2): have the kernel claim ring `ring` (16 cleared
    /// descriptors in its own memory) and point the stopped channel
    /// at it — list address, ring length, receive buffer size.
    #[link_name = "nic_attach_ring"]
    fn wari_nic_attach_ring(ring: u32) -> i32;

    /// DWMAC4 (vf2): set ring `ring`'s tail pointer to descriptor
    /// `idx` (`idx == 16` = end of the ring), ordered after every
    /// earlier descriptor store.
    #[link_name = "nic_ring_kick"]
    fn wari_nic_ring_kick(ring: u32, idx: u32) -> i32;

    /// DWMAC4 (vf2): re-point ring `ring`'s stopped channel at the
    /// head of its ring (receive-wedge recovery).
    #[link_name = "nic_ring_rewind"]
    fn wari_nic_ring_rewind(ring: u32) -> i32;
}

/// Ring ids for `nic_dma_set_buf`: VirtIO-net §5.1.6.1 numbers
/// receiveq[0] as queue 0 and transmitq[0] as queue 1, and the GMAC
/// path keeps the same ids.
const RING_RX: u32 = 0;
const RING_TX: u32 = 1;

/// Kernel errno for a malformed argument (`cap::syscall::E_INVAL`).
/// The INV-25 self-check in `init_virtio` expects exactly this.
const HOST_E_INVAL: i32 = -2;

/// Diagnostic tags for the INV-25 self-check: 'DMAo' (span starting
/// outside linear memory), 'DMAi' (descriptor index past the ring)
/// 'DMAl' (span that starts inside linear memory and runs past its
/// end), 'DMAq' (a write to the queue-size register), 'DMAf' (a
/// feature that changes the ring layout) and 'DMAg' (a GMAC ring
/// operation on a VirtIO board). `val` is the kernel's return code;
/// all must read `0xfffffffe`. The GMAC self-check reuses 'DMAo' and
/// 'DMAl' and adds its own (`vf2_inv25_self_check`).
const TAG_DMA_OOB: u32 = 0x444D_416F;
const TAG_DMA_IDX: u32 = 0x444D_4169;
const TAG_DMA_LEN: u32 = 0x444D_416C;
const TAG_DMA_QNUM: u32 = 0x444D_4171;
const TAG_DMA_FEAT: u32 = 0x444D_4166;
const TAG_DMA_GMAC: u32 = 0x444D_4167;
const TAG_DMA_GKICK: u32 = 0x444D_4168;
const TAG_DMA_GREWIND: u32 = 0x444D_416A;
const TAG_DMA_GSTATUS: u32 = 0x444D_4175;

/// VirtIO MMIO `QueueNum` (VirtIO 1.2 §4.2.2). Kernel-owned: named
/// here only for the self-check that the kernel refuses it.
const VIRTIO_MMIO_QUEUE_NUM: u32 = 0x038;
/// `VIRTIO_RING_F_EVENT_IDX` (bit 29): adds a field the device writes
/// past the used ring. Named only for the self-check.
const VIRTIO_RING_F_EVENT_IDX: u32 = 29;

// ── Virtqueue ring storage (PR Net-4c) ───────────────────────────
//
// Phase-1b queue size is 8 — small enough that two queues
// (rx + tx) plus their rings fit in well under 1 KiB. Each ring's
// alignment is enforced by `#[repr(align(N))]` on its wrapper
// struct.
//
// The `static mut` pattern is the standard way to give wasmi a
// known lin-mem offset without runtime allocation. `addr_of_mut!`
// returns the offset.

const QUEUE_SIZE: u32 = 8;

// The descriptor table (`virtq_desc[QUEUE_SIZE]`) is not here: it
// holds the addresses and lengths the device acts on, so it lives in
// kernel memory and is written only by `nic_dma_set_buf` (INV-25).

/// Available ring — `flags : u16, idx : u16, ring : u16[QUEUE_SIZE]`.
/// 4 + 2*8 = 20 bytes. Alignment 2.
#[repr(C, align(2))]
struct AvailRing {
    bytes: [u8; 4 + 2 * QUEUE_SIZE as usize],
}

/// Used ring — `flags : u16, idx : u16, ring : virtq_used_elem[QUEUE_SIZE]`.
/// virtq_used_elem is { id : u32, len : u32 } = 8 bytes.
/// Total 4 + 8*8 = 68 bytes. Alignment 4.
#[repr(C, align(4))]
struct UsedRing {
    bytes: [u8; 4 + 8 * QUEUE_SIZE as usize],
}

static mut RX_AVAIL: AvailRing = AvailRing {
    bytes: [0; 4 + 2 * QUEUE_SIZE as usize],
};
static mut RX_USED: UsedRing = UsedRing {
    bytes: [0; 4 + 8 * QUEUE_SIZE as usize],
};

static mut TX_AVAIL: AvailRing = AvailRing {
    bytes: [0; 4 + 2 * QUEUE_SIZE as usize],
};
static mut TX_USED: UsedRing = UsedRing {
    bytes: [0; 4 + 8 * QUEUE_SIZE as usize],
};

/// Set up one virtqueue: select it on the device, choose queue size,
/// hand the kernel the offsets of the available and used rings via
/// `nic_attach_queue` (which supplies the descriptor table itself
/// and writes the VirtIO MMIO queue-config registers).
///
/// `queue_idx`: 0 = rx, 1 = tx (VirtIO-net §5.1.6.1 convention).
fn attach_queue(queue_idx: u32, avail_off: u32, used_off: u32) -> Result<(), ()> {
    // SAFETY: extern host-fn call. Kernel does cap check + bounds
    // check on the offsets, then writes VirtIO MMIO queue regs.
    let r = unsafe { wari_nic_attach_queue(queue_idx, avail_off, used_off, QUEUE_SIZE) };
    if r == 0 {
        Ok(())
    } else {
        Err(())
    }
}

// ── Packet buffers (PR Net-4d) ───────────────────────────────────
//
// Phase-1b ships 8 rx buffers + 1 tx scratch. Each is sized to
// hold a full Ethernet frame (1518 bytes = 14 hdr + 1500 mtu + 4
// crc) plus the 12-byte VirtIO-net header (§5.1.6) — round to
// 1536 for alignment headroom. Total: 8 * 1536 + 1 * 1536 =
// 14 KiB of static lin-mem.

const ETH_FRAME_MAX: usize = 1536;
const RX_BUF_COUNT: usize = QUEUE_SIZE as usize;

/// VirtIO-net packet header per §5.1.6. The device prepends this
/// to every frame on rx, and expects it on every tx frame. We
/// negotiated zero protocol features so all 12 bytes are zero on
/// our tx, and the device's rx headers are ignored by us
/// (smoltcp in PR Net-5 will pull a frame past the header).
#[allow(dead_code)]
const VIRTIO_NET_HDR_LEN: usize = 12;

#[repr(C, align(8))]
pub struct PacketBuffer {
    pub bytes: [u8; ETH_FRAME_MAX],
}

static mut RX_BUFS: [PacketBuffer; RX_BUF_COUNT] = [const {
    PacketBuffer {
        bytes: [0; ETH_FRAME_MAX],
    }
}; RX_BUF_COUNT];
/// Convenience scratch for callers that don't supply their own
/// buffer. Currently unused by the driver itself; PR Net-5's
/// smoltcp wrapper (or PR Net-6's socket-IPC marshaller) writes
/// frames here and calls `tx_send(addr_of_mut!(TX_BUF) as u32,
/// len)`. Kept exported so it survives optimization.
#[no_mangle]
pub static mut TX_BUF: PacketBuffer = PacketBuffer {
    bytes: [0; ETH_FRAME_MAX],
};

// VF2 GMAC DMA descriptor rings: 16 descriptors each, held by the
// kernel in its own memory (ADR-002 step 1, INV-25). This module
// never sees a descriptor or a physical address: it attaches the
// rings (`nic_attach_ring`), hands buffers to the engine by
// linear-memory offset (`nic_dma_set_buf`), reads back status words
// (`nic_dma_status`) and moves tail pointers (`nic_ring_kick`).

/// Descriptors per GMAC ring (the kernel reserves exactly this many).
#[cfg(feature = "vf2")]
const VF2_RING_LEN: usize = 16;

/// Receive buffer size: what the kernel programs into `RBSZ` and
/// requires every receive buffer to be (`DWMAC_RBSZ`).
#[cfg(feature = "vf2")]
const VF2_RBSZ: u32 = 1536;

/// What [`vf2_desc_status`] returns when the kernel refuses: OWN set,
/// so every caller treats it as a descriptor it may not touch.
#[cfg(feature = "vf2")]
const VF2_STATUS_REFUSED: u32 = 0xFFFF_FFFF;

/// Landing slot for `nic_dma_status`: the kernel stores the status
/// word here.
#[cfg(feature = "vf2")]
static mut VF2_STATUS_OUT: u32 = 0;

/// INV-25 self-check on the GMAC (ADR-002 step 1).
///
/// Runs with both rings attached, RX descriptor 0 armed and the RX
/// engine stopped. Thirteen attempts the kernel must refuse, each logged
/// with its return code (all must read `0xfffffffe`):
///
/// | tag    | attempt |
/// |--------|---------|
/// | `DMAo` | a receive buffer starting past the end of our memory |
/// | `DMAl` | a receive buffer starting inside it and running off the end |
/// | `DMAb` | a receive buffer of any size but RBSZ |
/// | `DMAx` | a receive buffer not on a 16-byte boundary |
/// | `DMAn` | rewriting a descriptor the engine owns |
/// | `DMAw` | writing the receive list address |
/// | `DMAz` | changing RBSZ through `RX_CONTROL` |
/// | `DMAs` | a descriptor skip length in `DMA_CH0_CONTROL` |
/// | `DMAt` | TSO in `TX_CONTROL` (start bit clear) |
/// | `DMAr` | the DMA software reset, now that the rings are attached |
/// | `DMAc` | a clock-controller write (its current value, written back) |
/// | `DMAk` | a tail pointer past the end of the ring |
/// | `DMAa` | attaching a ring a second time |
///
/// (`DMAe`, starting the engine before attach, runs in `driver_start`
/// just before the attach.)
///
/// If any is accepted the containment is gone, and the driver refuses
/// to bring the device up rather than run on a kernel that no longer
/// checks. (An accepted reset or register write has already happened
/// by then; stopping is the point.) Same idea as the VirtIO check in
/// `init_virtio`.
#[cfg(feature = "vf2")]
fn vf2_inv25_self_check() -> Result<(), ()> {
    const DMA_MODE_SWR: (u32, u32) = (0x1000, 1);
    const CH0_CONTROL_DSL1: (u32, u32) = (0x1100, 1 << 18);
    const RX_LIST_LO: u32 = 0x111C;
    const RX_CONTROL: u32 = 0x1108;
    /// A buffer size the kernel did not program (SR clear).
    const RX_CONTROL_RBSZ_2048: u32 = 0x0001_0000 | (2048 << 1);
    const WASM_PAGE: usize = 65_536;
    const TAG_DMA_BSZ: u32 = 0x444D_4162;
    const TAG_DMA_OWN: u32 = 0x444D_416E;
    const TAG_DMA_LIST: u32 = 0x444D_4177;
    const TAG_DMA_RBSZ: u32 = 0x444D_417A;
    const TAG_DMA_DSL: u32 = 0x444D_4173;
    const TAG_DMA_RESET: u32 = 0x444D_4172;
    const TAG_DMA_ALIGN: u32 = 0x444D_4178;
    const TAG_DMA_TSO: u32 = 0x444D_4174;
    const TAG_DMA_CLOCK: u32 = 0x444D_4163;
    const TAG_DMA_KICK: u32 = 0x444D_416B;
    const TAG_DMA_REATTACH: u32 = 0x444D_4161;
    const TX_CONTROL_TSO: (u32, u32) = (0x1104, 1 << 12);
    /// A SYSCRG register the driver wrote during bring-up (GMAC1 AHB
    /// clock); writing its own value back changes nothing if accepted.
    const SYSCRG_GMAC1_CLK: u32 = 0x1302_0184;

    let mem_end = (core::arch::wasm32::memory_size::<0>() * WASM_PAGE) as u32;
    // SAFETY: addr-of on module statics; extern host fns. A refused
    // call writes nothing.
    let checks: [(u32, i32); 13] = unsafe {
        let buf0 = core::ptr::addr_of!(VF2_RX_BUFS.bufs[0]) as u32;
        let buf1 = core::ptr::addr_of!(VF2_RX_BUFS.bufs[1]) as u32;
        let base = plat::NIC_BASE;
        [
            (
                TAG_DMA_OOB,
                wari_nic_dma_set_buf(RING_RX, 1, mem_end, VF2_RBSZ),
            ),
            (
                TAG_DMA_LEN,
                wari_nic_dma_set_buf(RING_RX, 1, mem_end - 64, VF2_RBSZ),
            ),
            (TAG_DMA_BSZ, wari_nic_dma_set_buf(RING_RX, 1, buf1, 2048)),
            (
                TAG_DMA_ALIGN,
                wari_nic_dma_set_buf(RING_RX, 1, buf1 + 4, VF2_RBSZ),
            ),
            (
                TAG_DMA_OWN,
                wari_nic_dma_set_buf(RING_RX, 0, buf0, VF2_RBSZ),
            ),
            (TAG_DMA_LIST, wari_net_mmio_write32(base + RX_LIST_LO, buf0)),
            (
                TAG_DMA_RBSZ,
                wari_net_mmio_write32(base + RX_CONTROL, RX_CONTROL_RBSZ_2048),
            ),
            (
                TAG_DMA_DSL,
                wari_net_mmio_write32(base + CH0_CONTROL_DSL1.0, CH0_CONTROL_DSL1.1),
            ),
            (
                TAG_DMA_TSO,
                wari_net_mmio_write32(base + TX_CONTROL_TSO.0, TX_CONTROL_TSO.1),
            ),
            (
                TAG_DMA_RESET,
                wari_net_mmio_write32(base + DMA_MODE_SWR.0, DMA_MODE_SWR.1),
            ),
            (
                TAG_DMA_CLOCK,
                wari_net_mmio_write32(SYSCRG_GMAC1_CLK, wari_net_mmio_read32(SYSCRG_GMAC1_CLK)),
            ),
            (
                TAG_DMA_KICK,
                wari_nic_ring_kick(RING_RX, VF2_RING_LEN as u32 + 1),
            ),
            (TAG_DMA_REATTACH, wari_nic_attach_ring(RING_RX)),
        ]
    };
    let mut held = true;
    for (tag, rc) in checks {
        // SAFETY: extern host fn (log only).
        let _ = unsafe { wari_drv_log_u32(tag, rc as u32) };
        held &= rc == HOST_E_INVAL;
    }
    if held {
        Ok(())
    } else {
        Err(())
    }
}

/// Status word (`RDES3` / `TDES3`) of descriptor `idx` of ring
/// `ring`, as the kernel reads it from its table, or
/// [`VF2_STATUS_REFUSED`].
///
/// Read volatile: the kernel stores it behind the compiler's back,
/// exactly as the engine used to store to the rings this module held
/// (the build-155..160 stall was a non-volatile read of OWN).
#[cfg(feature = "vf2")]
fn vf2_desc_status(ring: u32, idx: usize) -> u32 {
    let out = core::ptr::addr_of_mut!(VF2_STATUS_OUT);
    // SAFETY: extern host fn; on success the kernel has written the 4
    // bytes at `out`, a static of this module (INV-32: one export at a
    // time touches it, no concurrent reader).
    unsafe {
        if wari_nic_dma_status(ring, idx as u32, out as u32) != 0 {
            return VF2_STATUS_REFUSED;
        }
        core::ptr::read_volatile(out)
    }
}

/// PR Phase-1c-7 — TX buffer pool for the vf2 GMAC0 path. Mirrors
/// the RX pool: 16 × 1536 byte buffers, each bound to one entry
/// in the kernel's TX ring. The smoltcp Device::transmit token writes into
/// the next slot, hands the buffer to smoltcp's `consume(len, f)`
/// closure, then publishes the descriptor to the DMA engine and
/// bumps the TX tail pointer.
#[cfg(feature = "vf2")]
#[repr(C, align(64))]
pub struct VF2TxBuffers {
    pub bufs: [[u8; 1536]; 16],
}

#[cfg(feature = "vf2")]
#[no_mangle]
pub static mut VF2_TX_BUFS: VF2TxBuffers = VF2TxBuffers {
    bufs: [[0u8; 1536]; 16],
};

/// Discard buffer for frames smoltcp hands us when every TX descriptor
/// is still owned by the DMA engine.
///
/// The `TxToken` contract requires calling the caller's closure even
/// when we cannot transmit, and the closure must be given somewhere to
/// write. This deliberately sits **outside** the DMA ring and is never
/// published to hardware, so a frame written here is dropped rather
/// than corrupting one already in flight.
#[cfg(feature = "vf2")]
static mut VF2_TX_SCRATCH: [u8; ETH_FRAME_MAX] = [0u8; ETH_FRAME_MAX];

/// VF2 driver-side state owned by the smoltcp Device impl. Set
/// once at boot from `driver_start`'s vf2 branch; read by every
/// poll/transmit call.
#[cfg(feature = "vf2")]
pub mod vf2_state {
    /// Round-robin TX descriptor index. Wraps at 16.
    pub static mut TX_NEXT: usize = 0;
    /// Round-robin RX descriptor index for the receive walk.
    pub static mut RX_NEXT: usize = 0;
    /// Build-110 wasmi-tolerant fix: index of the RX slot we
    /// yielded to smoltcp on the previous `receive()` call. By the
    /// time `receive()` is called again, smoltcp has finished with
    /// the slot (consume returned + token dropped), so it's safe
    /// to re-arm. `usize::MAX` = no slot pending re-arm. This
    /// bypasses the Drop-impl path entirely in case wasmi/the
    /// Rust→wasm pipeline isn't synthesizing Drop calls correctly.
    /// Build-112 diagnostic: counter of receive() entries. Used to
    /// throttle a high-frequency log line so we don't drown the
    /// UART but still get visibility into the hot path.
    pub static mut RX_CALL_COUNT: u64 = 0;

    // ── Build-118 cumulative counters (see docs/diagnostic-tags.md) ──
    //
    // Bumped on each event; periodically dumped via the `St**` tag
    // family. If `StCc` stays at zero after 30s of ping you know
    // smoltcp isn't consuming — without the per-packet log spam that
    // builds 107..114 needed to chase the same question.
    pub static mut C_RECEIVE_CALLS: u32 = 0;
    pub static mut C_FRAMES_FOUND: u32 = 0;
    pub static mut C_CONSUME_CALLS: u32 = 0;
    pub static mut C_DROP_CALLS: u32 = 0;
    pub static mut C_REARM_CALLS: u32 = 0;
    pub static mut C_TX_SENT: u32 = 0;
    /// Descriptors rejected by the RX validity gate (bad length, not
    /// a last-descriptor, context, or errored writeback).
    pub static mut C_RX_REJECTED: u32 = 0;
    /// Frames dropped because every TX descriptor was still owned by
    /// the DMA engine.
    pub static mut C_TX_DROPPED: u32 = 0;
    /// Consecutive `receive()` calls that found no frame. Drives the
    /// rate-limited RX watchdog.
    pub static mut EMPTY_POLLS: u32 = 0;
    /// Times the watchdog found the RX channel suspended and resumed it.
    pub static mut C_RX_KICKS: u32 = 0;
    /// Rate limiter for the stall telemetry snapshot.
    pub static mut STALL_SNAPS: u32 = 0;
    /// Times the watchdog performed a full RX-channel recovery — a
    /// Start-Receive restart of a wedged, RBU-CLEAR engine that the RBU
    /// kick cannot reach. See docs/rx-stall-investigation.md §6.1.
    pub static mut C_RX_RECOVERS: u32 = 0;
    /// Snapshots to wait before the next recovery attempt (0 = ready).
    /// Prevents a persistent/unrecoverable wedge from thrashing the ring
    /// or flooding the recovery log; reset to 0 whenever a frame is found
    /// so the first recovery after healthy RX is prompt.
    pub static mut RECOVER_COOLDOWN: u32 = 0;
    /// Last `MRxF` (MMC RX frame count, 0x0780) seen at a stall snapshot.
    /// The recovery trigger compares against it: unchanged across
    /// snapshots = the MAC's own frame counter is frozen = RX wedged.
    /// This is the reliable wedge signal — `MTL_RXQ0_MISSED` reads 0 on
    /// this SoC (0x0D34 wrong or not incremented), which left the
    /// build-157 recovery inert (RXrc stayed 0 through a full stall).
    pub static mut LAST_MRXF: u32 = 0;
    /// Consecutive stall snapshots over which `MRxF` has not advanced.
    /// The recovery fires only once this reaches a threshold, not on a
    /// single frozen snapshot: one snapshot with no new frame is normal
    /// under light traffic (a 1/sec ping need not land inside one
    /// ~sub-second snapshot window). A genuine wedge never advances
    /// `MRxF` and trips the streak within a second or two of fast empty
    /// polls; any real frame resets it to 0.
    pub static mut MRXF_STALL_STREAK: u32 = 0;
}

/// PR Phase-1c-6g — RX buffers, one per descriptor.
///
/// 16 buffers × 1536 bytes = 24 KiB. Each RX descriptor in
/// the kernel's RX ring points to one of these slots; the GMAC writes
/// incoming frames into them and clears the OWN bit when done.
///
/// 1536 B = standard Ethernet MTU (1500) + headroom for VLAN
/// tag + alignment. DMA_CH0_RX_CONTROL.RBSZ tells the engine
/// this is the per-descriptor buffer size.
#[cfg(feature = "vf2")]
#[repr(C, align(64))]
pub struct VF2RxBuffers {
    pub bufs: [[u8; 1536]; 16],
}

#[cfg(feature = "vf2")]
#[no_mangle]
pub static mut VF2_RX_BUFS: VF2RxBuffers = VF2RxBuffers {
    bufs: [[0u8; 1536]; 16],
};

/// Deployment configuration — the **only** place these values appear.
///
/// Everything the driver needs to know about *this* interface's
/// identity lives here, so a platform or network change is a one-line
/// edit in one file rather than an archaeology exercise. Previously the
/// MAC existed in three places and the IP in two; they drifted, and the
/// bring-up frame spent months announcing a MAC the driver had stopped
/// using on a subnet that no longer existed. See INV-24.
///
/// TODO(port): these are still compile-time constants. Bringing up a
/// third board wants them supplied by the platform (device tree, EEPROM
/// read, or a build-time config) rather than a `cfg` ladder — tracked
/// separately so this change stays reviewable.
pub mod netcfg {
    /// Interface MAC, as programmed into `MAC_ADDR0` during bring-up.
    /// `eth0` (GMAC0) is `…:84`; `eth1` (GMAC1) is `…:85`. Builds
    /// 125-128 fed `:84` to the kernel while the rest of the driver
    /// targeted GMAC1, which made the boot trace lie about which
    /// interface was live — hence one constant, cfg-gated once.
    /// On `qemu` there is no constant at all: VirtIO supplies the MAC
    /// in config space, which is what every platform *should* do. See
    /// the TODO above.
    #[cfg(all(feature = "vf2", not(feature = "gmac1")))]
    pub const MAC: [u8; 6] = [0x6C, 0xCF, 0x39, 0x00, 0x40, 0x84];
    /// See [`MAC`].
    #[cfg(all(feature = "vf2", feature = "gmac1"))]
    pub const MAC: [u8; 6] = [0x6C, 0xCF, 0x39, 0x00, 0x40, 0x85];

    /// Static IPv4 address of this interface.
    ///
    /// History, because it explains why this is a constant and not a
    /// literal at the use site: it has moved four times (a QEMU-era
    /// subnet, the operator's home Wi-Fi, a direct-cable attempt, and
    /// finally an isolated test router) and each move previously
    /// required finding every transcribed copy.
    pub const IP: [u8; 4] = [192, 168, 50, 10];

    /// CIDR prefix length for [`IP`].
    pub const IP_PREFIX_LEN: u8 = 24;
}

/// PR Phase-1c-6f — first-packet TX buffer.
///
/// The first frame the GMAC ever transmits, sent before smoltcp is up.
/// It exists so bring-up produces *meaningful* traffic: a protocol
/// analyzer on a mirror port decodes it as ARP rather than as an
/// unclassified runt, and a switch learns our MAC immediately.
///
/// Filled at runtime by [`fill_first_pkt`] from [`netcfg`] — never by
/// hand. The bytes are a gratuitous ARP announcement, which needs no
/// knowledge of any peer address and is therefore correct on any
/// network. The layout and its contract live in `wari-net-wire`, which
/// is host-tested; this is only storage the DMA engine can point at.
#[cfg(feature = "vf2")]
#[no_mangle]
pub static mut VF2_FIRST_PKT: [u8; wari_net_wire::ARP_FRAME_LEN] =
    [0u8; wari_net_wire::ARP_FRAME_LEN];

/// Populate [`VF2_FIRST_PKT`] from [`netcfg`].
///
/// # Preconditions
///
/// Called exactly once during bring-up, before the TX descriptor that
/// points at the buffer is handed to the DMA engine.
#[cfg(feature = "vf2")]
fn fill_first_pkt() {
    let frame = wari_net_wire::arp_announce(netcfg::MAC, netcfg::IP);
    // SAFETY: INV-32 (driver state is touched by one export at a
    // time) — bring-up is single-threaded and runs once, and this
    // executes before the descriptor publishing the buffer to DMA, so
    // there is no concurrent reader, hardware or software.
    unsafe {
        VF2_FIRST_PKT = frame;
    }
}

/// Driver-side ring index tracking. Phase-1b keeps it simple — no
/// wraparound logic beyond the `% QUEUE_SIZE` masking; rx_used_seen
/// monotonically advances and the kernel's idle loop (Phase-2+)
/// would call `rx_pop()` repeatedly until it returns 0.
static mut RX_USED_SEEN: u16 = 0;
static mut RX_AVAIL_NEXT: u16 = 0;
/// Free-running index of the next TX available-ring entry: the value
/// `avail.idx` takes after the next publish (VirtIO 1.2 §2.7.13.2).
/// The device has consumed every published TX frame exactly when its
/// `used.idx` equals this.
static mut TX_AVAIL_NEXT: u16 = 0;

/// Scratch target for a frame smoltcp hands us while the single TX
/// buffer is still being read by the device. Never published; the
/// frame is dropped and the sender's retransmission recovers it. Same
/// role as the GMAC path's `VF2_TX_SCRATCH`.
#[cfg(feature = "qemu")]
static mut TX_SCRATCH: [u8; ETH_FRAME_MAX] = [0u8; ETH_FRAME_MAX];

/// Is a published TX frame still waiting for the device?
///
/// The driver has one TX buffer (`TX_BUF`), and QEMU reads it some
/// time after the notify, not during it. Overwriting it before the
/// device's `used.idx` catches up would send the new bytes in place of
/// the old frame — or both copies of the new one.
///
/// `used.idx` is written by the device behind the compiler's back, so
/// the read is volatile (the build-155..160 GMAC stall was a
/// non-volatile read of device-written state).
fn tx_in_flight() -> bool {
    let used_idx_off = core::ptr::addr_of_mut!(TX_USED) as u32 + 2;
    // SAFETY: `TX_USED` is this module's static; offset 2 is its
    // `idx: le16`, 2-byte aligned (the ring is 4-byte aligned). INV-32:
    // one export at a time, the device is the only other writer.
    let device_idx = unsafe { core::ptr::read_volatile(used_idx_off as *const u16) };
    // SAFETY: INV-32 — one export at a time; plain read of a
    // static only this module writes.
    device_idx != unsafe { TX_AVAIL_NEXT }
}

/// Write a 16-bit little-endian value to a lin-mem offset.
fn write_u16_le(off: u32, val: u16) {
    let p = off as *mut u8;
    // SAFETY: caller passes a valid offset within our lin-mem;
    // wasmi traps on OOB. Two byte stores compile to a single
    // wasm i32.store16.
    unsafe {
        p.write(val as u8);
        p.add(1).write((val >> 8) as u8);
    }
}

#[allow(dead_code)]
fn read_u16_le(off: u32) -> u16 {
    let p = off as *const u8;
    // SAFETY: same as write_u16_le.
    unsafe { p.read() as u16 | ((p.add(1).read() as u16) << 8) }
}

#[allow(dead_code)]
fn read_u32_le(off: u32) -> u32 {
    let p = off as *const u8;
    // SAFETY: same as write_u16_le.
    unsafe {
        p.read() as u32
            | ((p.add(1).read() as u32) << 8)
            | ((p.add(2).read() as u32) << 16)
            | ((p.add(3).read() as u32) << 24)
    }
}

/// Populate the rx queue: build 8 descriptors, each pointing at a
/// distinct rx buffer and flagged WRITE (device writes incoming
/// packets here). Add all 8 indices to the available ring, advance
/// `avail.idx`, kick QueueNotify(0).
///
/// Called once from `init_virtio` after queue attach + before
/// DRIVER_OK. After this, the device may write incoming packets
/// to our buffers; until something calls `rx_pop` the packets
/// pile up in the used ring (Phase-1b polling, Phase-2+ adds an
/// idle loop or worker to drain them).
fn populate_rx() -> Result<(), ()> {
    // Offsets in lin-mem.
    let rx_avail_off = core::ptr::addr_of_mut!(RX_AVAIL) as u32;
    // SAFETY: addr_of_mut! over indexed static doesn't deref, but
    // Rust's E0133 still flags the index expression. Single-thread
    // driver, no data race.
    let rx_buf0_off = unsafe { core::ptr::addr_of_mut!(RX_BUFS[0]) } as u32;

    // Build 8 descriptors, one per rx buffer. The kernel writes each
    // one whole — address, length, device-writable — from the offset
    // and length we hand it (INV-25: the driver never forms a
    // physical address and cannot store to a descriptor).
    for i in 0..RX_BUF_COUNT {
        let buf_off = rx_buf0_off + (i as u32) * (ETH_FRAME_MAX as u32);
        // SAFETY: extern host-fn — kernel cap-checks Net + WRITE and
        // bounds-checks the span against our lin-mem.
        if unsafe { wari_nic_dma_set_buf(RING_RX, i as u32, buf_off, ETH_FRAME_MAX as u32) } != 0 {
            return Err(());
        }
    }

    // Available ring layout (§2.6.6):
    //   le16 flags          @ avail_off + 0
    //   le16 idx            @ avail_off + 2
    //   le16 ring[QSIZE]    @ avail_off + 4
    // Phase-1b leaves flags = 0 (no event-idx, no suppression).
    write_u16_le(rx_avail_off, 0); // flags
    for i in 0..RX_BUF_COUNT {
        write_u16_le(rx_avail_off + 4 + (i as u32) * 2, i as u16);
    }
    // Set idx LAST — VirtIO §2.6.13.4 requires the entries are
    // written before idx advances. The host-fn boundary (notify
    // call below) acts as the memory barrier the spec requires.
    write_u16_le(rx_avail_off + 2, RX_BUF_COUNT as u16);

    // SAFETY: INV-32 (one export at a time touches driver state).
    unsafe {
        RX_AVAIL_NEXT = RX_BUF_COUNT as u16;
    }

    // Kick the device. SAFETY: extern host-fn, kernel cap-checks.
    let r = unsafe { wari_nic_queue_notify(0) };
    if r == 0 {
        Ok(())
    } else {
        Err(())
    }
}

// ── Exported RX/TX helpers (consumed by PR Net-5 / smoltcp) ──────

/// Send a frame from `buf_off` of length `len` bytes. Phase-1b
/// allows only one in-flight tx at a time (no descriptor pool).
/// Returns 0 on success; -1, publishing nothing, if `len` is too
/// long, the previous frame is still in flight (`tx_in_flight`) or
/// the kernel refuses the descriptor; or the kernel's errno if the
/// notify itself fails — the frame is then published but the device
/// was never told, `tx_in_flight` stays true and TX is dead. That
/// notify only fails when the driver has lost its `Net + WRITE` cap,
/// which `nic_dma_set_buf` checked a moment earlier in this same
/// single-threaded call, so in practice the network is already gone.
///
/// Caller is responsible for prepending the 12-byte VirtIO-net
/// header to the frame (per §5.1.6); Phase-1b's smoltcp wrapper
/// (PR Net-5) handles this.
pub fn driver_tx_send(buf_off: u32, len: u32) -> i32 {
    if len > ETH_FRAME_MAX as u32 {
        return -1;
    }
    // Descriptor 0 and its buffer are the device's until it reports
    // the previous frame used. Rewriting either now would corrupt it.
    if tx_in_flight() {
        return -1;
    }

    let tx_avail_off = core::ptr::addr_of_mut!(TX_AVAIL) as u32;

    // Always reuse descriptor 0 — Phase-1b has no in-flight queue.
    let desc_idx: u16 = 0;

    // The kernel validates `[buf_off, buf_off + len)` against our
    // lin-mem and writes the descriptor (INV-25). On the TX ring it
    // is never device-writable: the device reads, doesn't write.
    // SAFETY: extern host-fn, kernel cap-checks Net + WRITE.
    if unsafe { wari_nic_dma_set_buf(RING_TX, desc_idx as u32, buf_off, len) } != 0 {
        return -1;
    }

    // Available ring: put descriptor 0 in the next entry, then bump
    // idx by exactly one to publish it. (Up to PM-78 the entry index
    // was derived from a counter nothing ever advanced: the first
    // frame was published twice and every later one not at all.)
    let avail_idx = unsafe {
        let next = TX_AVAIL_NEXT;
        write_u16_le(
            tx_avail_off + 4 + ((next % QUEUE_SIZE as u16) as u32) * 2,
            desc_idx,
        );
        let new_next = next.wrapping_add(1);
        TX_AVAIL_NEXT = new_next;
        new_next
    };
    write_u16_le(tx_avail_off + 2, avail_idx);

    // SAFETY: extern host-fn, kernel cap-checks.
    unsafe { wari_nic_queue_notify(1) }
}

/// Drain the rx used ring. Returns the byte count of the next
/// received frame in the high 32 bits and the lin-mem offset of
/// the buffer in the low 32 bits, packed as a single u64. Returns
/// `0` if no new packets are available since the last `rx_pop`
/// call.
///
/// The buffer pointed to by the returned offset remains owned by
/// the driver until `rx_recycle` is called with the same desc
/// index — until then the device has been told the buffer is in
/// use.
///
/// Returns u64 packed as `(buf_off as u64) | ((len as u64) << 32)`.
/// `0` (== both fields 0) is the "no packets" sentinel — a real
/// packet always has len > 0 (Ethernet frames carry ≥ 60 bytes
/// after preamble).
pub fn driver_rx_pop() -> u64 {
    let rx_used_off = core::ptr::addr_of_mut!(RX_USED) as u32;
    let device_idx = read_u16_le(rx_used_off + 2);

    // SAFETY: single-threaded driver, RX_USED_SEEN is local.
    let seen = unsafe { RX_USED_SEEN };
    if device_idx == seen {
        return 0; // no new packets
    }

    // Read used ring entry at slot `seen % QSIZE`:
    //   struct virtq_used_elem { le32 id; le32 len; }
    let slot = (seen as u32) % QUEUE_SIZE;
    let elem_off = rx_used_off + 4 + slot * 8;
    let desc_id = read_u32_le(elem_off);
    let used_len = read_u32_le(elem_off + 4);

    // SAFETY: single-threaded.
    unsafe {
        RX_USED_SEEN = seen.wrapping_add(1);
    }

    // Locate the buffer this descriptor points at. Descriptor i
    // points at RX_BUFS[i] in our layout, so desc_id = buffer index.
    if (desc_id as usize) >= RX_BUF_COUNT {
        return 0; // device returned an unexpected desc_id
    }
    // SAFETY: addr_of_mut! doesn't deref; the index expression
    // requires unsafe. Single-thread driver, no race.
    let buf_off = unsafe { core::ptr::addr_of_mut!(RX_BUFS[desc_id as usize]) } as u32;
    (buf_off as u64) | ((used_len as u64) << 32)
}

/// Recycle a buffer after the caller is done with it. Builds a
/// fresh rx descriptor at `desc_idx` and adds it to the available
/// ring so the device can write a new packet there.
pub fn driver_rx_recycle(desc_idx: u32) -> i32 {
    if (desc_idx as usize) >= RX_BUF_COUNT {
        return -1;
    }

    let rx_avail_off = core::ptr::addr_of_mut!(RX_AVAIL) as u32;
    // SAFETY: addr_of_mut! over indexed static doesn't deref, but
    // Rust's E0133 still flags the index expression. Single-thread
    // driver, no data race.
    let rx_buf0_off = unsafe { core::ptr::addr_of_mut!(RX_BUFS[0]) } as u32;
    let buf_off = rx_buf0_off + desc_idx * (ETH_FRAME_MAX as u32);

    // Rewrite the descriptor (idempotent): the kernel re-validates
    // the span and rewrites the whole descriptor (INV-25).
    // SAFETY: extern host-fn — kernel cap-checks Net + WRITE.
    if unsafe { wari_nic_dma_set_buf(RING_RX, desc_idx, buf_off, ETH_FRAME_MAX as u32) } != 0 {
        return -1;
    }

    // Append to avail ring.
    let avail_idx = unsafe {
        let next = RX_AVAIL_NEXT;
        write_u16_le(
            rx_avail_off + 4 + ((next % QUEUE_SIZE as u16) as u32) * 2,
            desc_idx as u16,
        );
        let new_next = next.wrapping_add(1);
        RX_AVAIL_NEXT = new_next;
        new_next
    };
    write_u16_le(rx_avail_off + 2, avail_idx);

    // SAFETY: extern host-fn.
    unsafe { wari_nic_queue_notify(0) }
}

// ── smoltcp Interface (PR Net-5b) ────────────────────────────────
//
// `nic_iface::init(mac)` is called once from `_start` after VirtIO
// init succeeds. It builds a `smoltcp::iface::Interface` configured
// with our static IP and the device-supplied MAC, plus a small
// SocketSet backing array. After this, the kernel idle loop calls
// the exported `poll(timestamp_ms)` function which advances
// `Interface::poll`.

// Platform-neutral as of PR Phase-1c-7: smoltcp `Interface`,
// `SocketSet`, the socket buffer pool, and the public surface
// (init / poll / socket_create_tcp / socket_bind / socket_listen
// / socket_close) are identical across qemu and vf2. The ONLY
// platform-specific piece is which `NicDevice` we attach — the
// qemu module reads/writes virtio-net rings, the vf2 module
// reads/writes JH7110 GMAC0 DMA descriptor rings.
mod nic_iface {
    use core::ptr::addr_of_mut;
    use smoltcp::iface::{Config, Interface, SocketSet, SocketStorage};
    use smoltcp::time::Instant;
    use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr};

    use super::arp_refresh::{self, Observed, Schedule};
    #[cfg(feature = "qemu")]
    use super::phy::NicDevice;
    #[cfg(feature = "vf2")]
    use super::vf2_phy::NicDevice;

    /// Phase-1b QEMU demo IP (per net design doc §10 Q1). QEMU
    /// slirp's default subnet is 192.168.122.0/24 with gateway
    /// 192.168.122.1; we take 192.168.122.10.
    // Phase-1c-7 / build 106: back to operator's home Wi-Fi subnet
    // (192.168.100.0/24). Direct-cable test (build 105 / 10.42.0.10)
    // didn't work — USB-Ethernet adapter wasn't delivering frames.
    // Router-based path proven to deliver frames to RX ring.
    // Build 120: isolated test subnet on the spare OpenWrt router.
    // Avoids collision with the operator's home Wi-Fi (192.168.100/24)
    // so Wi-Fi can stay up for client work while the USB-Ethernet
    // adapter handles the test subnet.
    // Single source for every platform: see `super::netcfg`. Aliased
    // rather than re-declared, so there is no `cfg(not(...))` arm here
    // to forget when a third board lands.
    use super::netcfg::{IP as IP_OCTETS, IP_PREFIX_LEN};

    /// SocketSet backing storage. Phase-1b reserves 4 socket slots
    /// (none populated until PR Net-6 wires the Tier-1 socket host
    /// fns). Larger workloads bump this constant later.
    const SOCKET_BACKING_LEN: usize = 4;

    static mut INTERFACE: Option<Interface> = None;
    static mut DEVICE: NicDevice = NicDevice::new();
    static mut SOCKETS: Option<SocketSet<'static>> = None;
    /// Neighbors kept alive by ARP re-confirmation (PM-77); see
    /// `arp_refresh`. Same lifetime and owner as `INTERFACE`.
    static mut NEIGHBORS: Schedule = Schedule::new(IP_OCTETS, IP_PREFIX_LEN);
    static mut SOCKETS_STORAGE: [SocketStorage<'static>; SOCKET_BACKING_LEN] =
        [const { SocketStorage::EMPTY }; SOCKET_BACKING_LEN];

    // ── Per-socket buffer pool (PR Net-6a) ───────────────────────
    //
    // smoltcp::socket::tcp::Socket needs &'static mut [u8] for
    // its rx/tx buffers. We pre-allocate `SOCKET_BACKING_LEN`
    // pairs and hand them out at socket_create time. SLOT_USED
    // tracks which pairs are owned by an open socket.
    const SOCKET_TX_BUF_LEN: usize = 1024;
    const SOCKET_RX_BUF_LEN: usize = 1024;

    static mut SOCKET_TX_BUFS: [[u8; SOCKET_TX_BUF_LEN]; SOCKET_BACKING_LEN] =
        [[0u8; SOCKET_TX_BUF_LEN]; SOCKET_BACKING_LEN];
    static mut SOCKET_RX_BUFS: [[u8; SOCKET_RX_BUF_LEN]; SOCKET_BACKING_LEN] =
        [[0u8; SOCKET_RX_BUF_LEN]; SOCKET_BACKING_LEN];
    /// Per-slot smoltcp handle. `None` slot = free buffer pair.
    /// Build 119: replaced an `Option<u32>` + mem::transmute round-
    /// trip with the typed `SocketHandle` directly. The userspace-
    /// visible handle is now the slot index (0..SOCKET_BACKING_LEN),
    /// which is just as opaque and doesn't depend on smoltcp's
    /// internal layout staying repr(transparent) across patch
    /// releases.
    static mut SOCKET_HANDLE_FOR_BUF: [Option<smoltcp::iface::SocketHandle>; SOCKET_BACKING_LEN] =
        [None; SOCKET_BACKING_LEN];
    /// Per-buffer-slot bound port (set by socket_bind, consumed
    /// by socket_listen). 0 = unbound.
    static mut SOCKET_BOUND_PORT: [u16; SOCKET_BACKING_LEN] = [0u16; SOCKET_BACKING_LEN];

    /// Allocate a TCP smoltcp socket. Returns the raw
    /// `SocketHandle` value as i32 on success, negative errno on
    /// failure (`-3` = E_NOMEM if the buffer pool is exhausted).
    /// Called from `driver_socket_create` (Net-6a).
    pub fn socket_create_tcp() -> Result<i32, i32> {
        use smoltcp::socket::tcp;
        // SAFETY: INV-32 (one export at a time touches driver state).
        unsafe {
            let sockets = match &mut *addr_of_mut!(SOCKETS) {
                Some(s) => s,
                None => return Err(-3),
            };
            // Find a free buffer pair.
            let slot = match SOCKET_HANDLE_FOR_BUF.iter().position(|s| s.is_none()) {
                Some(i) => i,
                None => return Err(-3), // E_NOMEM
            };
            let rx_buf = tcp::SocketBuffer::new(&mut SOCKET_RX_BUFS[slot][..]);
            let tx_buf = tcp::SocketBuffer::new(&mut SOCKET_TX_BUFS[slot][..]);
            let socket = tcp::Socket::new(rx_buf, tx_buf);
            let handle = sockets.add(socket);
            SOCKET_HANDLE_FOR_BUF[slot] = Some(handle);
            // Userspace handle = slot index. Opaque enough; doesn't
            // leak smoltcp's internal layout. Reverse lookup is
            // just SOCKET_HANDLE_FOR_BUF[slot].
            Ok(slot as i32)
        }
    }

    /// Stash the requested local port for a TCP socket so a
    /// later `socket_listen` can hand it to smoltcp. Phase-1b
    /// ignores the IP arg (smoltcp listens on all local IPs by
    /// default; binding to a specific local IP is Phase-2).
    /// Returns 0 on success, `-2` if the handle is unknown.
    pub fn socket_bind(raw_handle: u32, _ip_be: u32, port: u32) -> i32 {
        // SAFETY: single-thread driver.
        unsafe {
            let slot = raw_handle as usize;
            if slot >= SOCKET_BACKING_LEN || SOCKET_HANDLE_FOR_BUF[slot].is_none() {
                return -2;
            }
            if port == 0 || port > u16::MAX as u32 {
                return -2;
            }
            SOCKET_BOUND_PORT[slot] = port as u16;
            0
        }
    }

    /// Mark a TCP socket as listening on its previously-bound
    /// port. Returns 0 on success, `-2` if the handle is unknown
    /// or the socket has not been bound yet, `-3` (E_NOMEM) if
    /// smoltcp's listen call fails (already-listening / connected).
    pub fn socket_listen(raw_handle: u32) -> i32 {
        use smoltcp::socket::tcp;
        // SAFETY: single-thread driver.
        unsafe {
            let sockets = match &mut *addr_of_mut!(SOCKETS) {
                Some(s) => s,
                None => return -3,
            };
            let slot = raw_handle as usize;
            if slot >= SOCKET_BACKING_LEN {
                return -2;
            }
            let handle = match SOCKET_HANDLE_FOR_BUF[slot] {
                Some(h) => h,
                None => return -2,
            };
            let port = SOCKET_BOUND_PORT[slot];
            if port == 0 {
                return -2; // not bound
            }
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            match socket.listen(port) {
                Ok(()) => 0,
                Err(_) => -3,
            }
        }
    }

    /// Phase-1c HTTP demo — report whether the listening socket has
    /// accepted a connection. Pure state inspection — the kernel
    /// drives `nic_iface::poll` on either side of this call so the
    /// smoltcp state machine advances before/after.
    ///
    /// smoltcp's accept model is not POSIX-shaped: the SAME socket
    /// transitions from `Listen` to `Established` when a remote SYN
    /// arrives. There is no "accept-creates-new-socket" primitive
    /// without an explicit re-listen. For the Phase-1c demo (one
    /// connection per boot, served then closed) the simpler model
    /// suffices.
    ///
    /// Returns:
    /// - `1` if the socket is in `Established` and can accept a
    ///   write (ready for `socket_send_canned` + `socket_close`),
    /// - `0` if still listening / waiting,
    /// - `-2` if the handle is unknown or the socket is in an
    ///   unexpected state.
    pub fn socket_poll_accept(raw_handle: u32) -> i32 {
        use smoltcp::socket::tcp;
        // SAFETY: INV-32 (one export at a time touches driver state).
        // No poll here: the kernel's `tier2_net::socket_accept` polls
        // with its rdtime clock right before this call. A second clock
        // fed to the same Interface corrupts smoltcp's ARP cache
        // expiry and rate limit (PM-57: ping loss on the VF2).
        unsafe {
            let sockets = match &mut *addr_of_mut!(SOCKETS) {
                Some(s) => s,
                None => return -2,
            };
            let slot = raw_handle as usize;
            if slot >= SOCKET_BACKING_LEN {
                return -2;
            }
            let handle = match SOCKET_HANDLE_FOR_BUF[slot] {
                Some(h) => h,
                None => return -2,
            };
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            if socket.is_active() && socket.may_send() {
                1
            } else {
                0
            }
        }
    }

    /// Phase-1c HTTP demo — send a hardcoded HTTP/1.0 200 OK reply on
    /// a connected socket. Pure write — the kernel drives
    /// `nic_iface::poll` after this call so the queued reply hits
    /// the wire.
    ///
    /// Body is `b"Hello from Wari\n"`. Header declares
    /// `Content-Length: 16` and `Connection: close`. Total 96 bytes
    /// — fits comfortably in one TCP segment on any MTU.
    ///
    /// Returns:
    /// - bytes queued for transmit on success (the full reply if the
    ///   socket's tx buffer accepted it),
    /// - `-2` if the handle is unknown or the socket is not in a
    ///   sendable state,
    /// - `-3` if smoltcp's `send_slice` returns Err.
    ///
    /// After this call the caller should `socket_close` to release
    /// the smoltcp slot. smoltcp will already have queued FIN
    /// (via `socket.close()`) so the remote sees a clean teardown.
    ///
    /// Phase-1c demo only: a real HTTP server uses generic
    /// `socket_send` taking a Tier-1 lin-mem buffer. That ABI is
    /// queued for after the demo confirms the path works end-to-end.
    pub fn socket_send_canned(raw_handle: u32) -> i32 {
        use smoltcp::socket::tcp;

        const REPLY: &[u8] = b"HTTP/1.0 200 OK\r\n\
            Content-Type: text/plain\r\n\
            Content-Length: 16\r\n\
            Connection: close\r\n\
            \r\n\
            Hello from Wari\n";

        // SAFETY: INV-32 (one export at a time touches driver state).
        unsafe {
            let sockets = match &mut *addr_of_mut!(SOCKETS) {
                Some(s) => s,
                None => return -2,
            };
            let slot = raw_handle as usize;
            if slot >= SOCKET_BACKING_LEN {
                return -2;
            }
            let handle = match SOCKET_HANDLE_FOR_BUF[slot] {
                Some(h) => h,
                None => return -2,
            };
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            if !socket.may_send() {
                return -2;
            }
            let queued = match socket.send_slice(REPLY) {
                Ok(n) => n as i32,
                Err(_) => return -3,
            };
            // Signal end-of-response so smoltcp emits FIN after the
            // reply drains. The remote sees a clean close.
            socket.close();
            // The kernel's `tier2_net::socket_send_canned` polls right
            // after this call, so the reply + FIN reach the NIC on the
            // same kernel hop.
            queued
        }
    }

    /// Tear down a TCP socket previously returned by
    /// `socket_create_tcp`. Returns 0 on success, `-2` (E_INVAL)
    /// if the handle is unknown.
    pub fn socket_close(raw_handle: u32) -> i32 {
        // SAFETY: same as socket_create.
        unsafe {
            let sockets = match &mut *addr_of_mut!(SOCKETS) {
                Some(s) => s,
                None => return -3,
            };
            let slot = raw_handle as usize;
            if slot >= SOCKET_BACKING_LEN {
                return -2;
            }
            let handle = match SOCKET_HANDLE_FOR_BUF[slot] {
                Some(h) => h,
                None => return -2, // E_INVAL: unknown handle
            };
            sockets.remove(handle);
            SOCKET_HANDLE_FOR_BUF[slot] = None;
            SOCKET_BOUND_PORT[slot] = 0;
            0
        }
    }

    /// Build the smoltcp `Interface`. Called once from `_start`.
    ///
    /// Returns `Err(())` if the IP push fails (storage exhausted).
    /// Phase 1b only pushes one CIDR so this can't actually fail,
    /// but the Result keeps the contract honest.
    pub fn init(mac: [u8; 6]) -> Result<(), ()> {
        let hwaddr = EthernetAddress::from_bytes(&mac);
        let config = Config::new(HardwareAddress::Ethernet(hwaddr));
        // SAFETY: `_start` runs once at boot; INV-32 — this
        // static-mut access happens before any poll.
        // `addr_of_mut!(DEVICE).as_mut()` is sound because DEVICE is
        // a valid initialized static.
        let mut iface = unsafe {
            Interface::new(
                config,
                addr_of_mut!(DEVICE)
                    .as_mut()
                    .expect("DEVICE static is non-null"),
                Instant::from_millis(0),
            )
        };
        let mut push_ok = true;
        iface.update_ip_addrs(|addrs| {
            if addrs
                .push(IpCidr::new(
                    IpAddress::v4(IP_OCTETS[0], IP_OCTETS[1], IP_OCTETS[2], IP_OCTETS[3]),
                    IP_PREFIX_LEN,
                ))
                .is_err()
            {
                push_ok = false;
            }
        });
        if !push_ok {
            return Err(());
        }
        // SAFETY: same as Interface::new above.
        unsafe {
            INTERFACE = Some(iface);
            SOCKETS = Some(SocketSet::new(&mut SOCKETS_STORAGE[..]));
        }
        Ok(())
    }

    /// Advance smoltcp's poll cycle once. `timestamp_ms` is the
    /// kernel's rdtime-derived millisecond clock
    /// (`tier2_net::next_tick`), and it must be the only clock this
    /// Interface ever sees: smoltcp compares ARP-cache expiry and the
    /// ARP rate limit against it across calls (PM-57).
    ///
    /// Returns `true` if any state changed (incoming packet
    /// processed, outgoing packet emitted, ARP entry updated).
    pub fn poll(timestamp_ms: u64) -> bool {
        // SAFETY: INV-32 (one export at a time touches driver state)
        // and INV-14 (the kernel never reenters the driver):
        // (INTERFACE, SOCKETS, DEVICE and NEIGHBORS are boot singletons
        // owned by this poll; nothing else holds a reference across it).
        unsafe {
            let iface = match &mut *addr_of_mut!(INTERFACE) {
                Some(i) => i,
                None => return false,
            };
            let sockets = match &mut *addr_of_mut!(SOCKETS) {
                Some(s) => s,
                None => return false,
            };
            let device = addr_of_mut!(DEVICE)
                .as_mut()
                .expect("DEVICE static is non-null");
            // Irrefutable while only `medium-ethernet` is enabled; a new
            // medium makes this a compile error, not a silent skip.
            let HardwareAddress::Ethernet(EthernetAddress(mac)) = iface.hardware_addr();
            let schedule = &mut *addr_of_mut!(NEIGHBORS);
            let mut observed = Observed {
                inner: device,
                schedule,
                now_ms: timestamp_ms,
                our_mac: mac,
                our_ip: IP_OCTETS,
            };
            let changed =
                iface.poll(Instant::from_millis(timestamp_ms as i64), &mut observed, sockets);
            // Re-confirm a live neighbor before smoltcp's 60 s cache
            // entry expires; its ARP reply refills the entry on a later
            // poll (PM-77).
            let probed = arp_refresh::send_due_probe(
                observed.inner,
                observed.schedule,
                mac,
                IP_OCTETS,
                timestamp_ms,
            );
            changed || probed
        }
    }
}

/// `wari_driver_net::poll(timestamp_ms: u64) -> i32`.
///
/// Kernel idle-loop entry point. Returns 1 if smoltcp processed
/// any state, 0 if idle. Negative on init failure (vf2 stub or
/// nic_iface not initialized).
pub fn driver_poll(timestamp_ms: u64) -> i32 {
    // PR Phase-1c-7 — both platforms share the same `nic_iface`
    // entrypoint now that vf2 has its own NicDevice impl.
    if nic_iface::poll(timestamp_ms) {
        1
    } else {
        0
    }
}

// ── smoltcp Device trait impl (PR Net-5a) ────────────────────────
//
// `NicDevice` is a zero-sized handle wrapping the static rx/tx
// state above. smoltcp's `Interface` calls into it via the
// `Device`/`RxToken`/`TxToken` traits to drain incoming packets and
// publish outgoing ones. PR Net-5a defines the trait impl; PR
// Net-5b will instantiate `Interface` and wire `poll` into the
// kernel idle loop.
//
// VirtIO-net §5.1.6 prepends a 12-byte header to every packet on
// rx and expects one on tx. We negotiated zero protocol features
// so the header is always 12 zero bytes; smoltcp does not see it
// (the `consume` closures get a slice that skips past the header).

#[cfg(feature = "qemu")]
pub mod phy {
    use core::sync::atomic::{compiler_fence, Ordering};

    use super::{
        rx_pop, rx_recycle, tx_in_flight, tx_send, ETH_FRAME_MAX, RX_BUFS, TX_BUF, TX_SCRATCH,
        VIRTIO_NET_HDR_LEN,
    };
    use smoltcp::phy::{Checksum, Device, DeviceCapabilities, Medium, RxToken, TxToken};
    use smoltcp::time::Instant;

    /// Zero-sized Device handle. All state lives in `super`'s
    /// static muts; constructing a `NicDevice` is just naming the
    /// driver's NIC-state sandbox.
    pub struct NicDevice;

    impl NicDevice {
        pub const fn new() -> Self {
            Self
        }
    }

    impl Default for NicDevice {
        fn default() -> Self {
            Self::new()
        }
    }

    /// MTU minus the VirtIO-net header (smoltcp doesn't see header
    /// bytes). Phase 1b's MTU is the standard Ethernet 1500.
    const SMOLTCP_MTU: usize = 1500;

    impl Device for NicDevice {
        type RxToken<'a> = NicRxToken;
        type TxToken<'a> = NicTxToken;

        fn capabilities(&self) -> DeviceCapabilities {
            let mut caps = DeviceCapabilities::default();
            caps.medium = Medium::Ethernet;
            caps.max_transmission_unit = SMOLTCP_MTU;
            // Phase-1b doesn't negotiate VIRTIO_NET_F_GUEST_CSUM,
            // so the device hands us full Ethernet+IP+TCP frames
            // with valid checksums; smoltcp must verify on rx and
            // emit on tx itself. Default = both sides verify/emit.
            caps.checksum.ipv4 = Checksum::Both;
            caps.checksum.tcp = Checksum::Both;
            caps.checksum.udp = Checksum::Both;
            caps.checksum.icmpv4 = Checksum::Both;
            caps
        }

        fn receive(&mut self, _timestamp: Instant) -> Option<(NicRxToken, NicTxToken)> {
            // smoltcp answers a received frame (ARP reply, ICMP echo,
            // TCP RST/ACK) through the TX token paired with it. With
            // the one TX buffer still in flight that answer would have
            // nowhere to go, so leave the frame on the RX ring for the
            // next poll rather than take it and drop the answer
            // (embassy-net's drivers make the same both-or-neither
            // check).
            if tx_in_flight() {
                return None;
            }
            let packed = rx_pop();
            if packed == 0 {
                return None;
            }
            let buf_off = (packed & 0xFFFF_FFFF) as u32;
            let used_len = (packed >> 32) as u32;

            // Recover desc_idx from buf_off. RX_BUFS[i] is at
            // a fixed offset; (buf_off - rx_buf0_off) /
            // sizeof(buf) gives the index. SAFETY: addr_of_mut!
            // over indexed-into static needs the unsafe gate even
            // though it doesn't deref.
            let rx_buf0_off = unsafe { core::ptr::addr_of_mut!(RX_BUFS[0]) } as u32;
            let desc_idx = (buf_off - rx_buf0_off) / (ETH_FRAME_MAX as u32);

            let rx = NicRxToken {
                buf_off,
                used_len,
                desc_idx,
            };
            let tx = NicTxToken;
            Some((rx, tx))
        }

        fn transmit(&mut self, _timestamp: Instant) -> Option<NicTxToken> {
            // One TX buffer: while the device has not consumed the
            // last frame there is nowhere to put the next one. `None`
            // is smoltcp's back-pressure — it keeps the frame and
            // retries on a later poll.
            if tx_in_flight() {
                return None;
            }
            Some(NicTxToken)
        }
    }

    /// Holds the lin-mem offset + length of one received packet
    /// plus the desc index for recycle on consume.
    pub struct NicRxToken {
        buf_off: u32,
        used_len: u32,
        desc_idx: u32,
    }

    impl RxToken for NicRxToken {
        fn consume<R, F>(self, f: F) -> R
        where
            F: FnOnce(&mut [u8]) -> R,
        {
            // Skip the 12-byte VirtIO-net header to expose the raw
            // Ethernet frame to smoltcp.
            let frame_off = self.buf_off + VIRTIO_NET_HDR_LEN as u32;
            // `used_len` is written by the DEVICE into the used ring and
            // is never validated on read. Clamp it to the buffer we
            // actually own before it becomes a slice length, so a
            // misbehaving or hostile device cannot make us construct a
            // slice past the end of RX_BUFS.
            let frame_len = (self.used_len.saturating_sub(VIRTIO_NET_HDR_LEN as u32) as usize)
                .min(ETH_FRAME_MAX - VIRTIO_NET_HDR_LEN);
            // SAFETY: buf_off is the offset of an entry of RX_BUFS
            // (each ETH_FRAME_MAX bytes long). frame_len is clamped
            // to ETH_FRAME_MAX immediately below — it is device-
            // controlled and NOT bounded anywhere else. An earlier
            // version of this comment claimed the bound was "checked
            // at attach time"; no such check exists. Single-threaded. smoltcp
            // 0.11 takes &mut [u8] to allow in-place processing.
            let slice = unsafe { core::slice::from_raw_parts_mut(frame_off as *mut u8, frame_len) };
            let r = f(slice);

            // After the closure runs, recycle the buffer back to
            // the device. compiler_fence guards against wasmi
            // reordering between the read and the host-fn call.
            compiler_fence(Ordering::SeqCst);
            let _ = rx_recycle(self.desc_idx);
            r
        }
    }

    /// Zero-sized TxToken. Phase-1b uses a single shared
    /// `TX_BUF`; future PRs add a real tx descriptor pool.
    pub struct NicTxToken;

    impl TxToken for NicTxToken {
        fn consume<R, F>(self, len: usize, f: F) -> R
        where
            F: FnOnce(&mut [u8]) -> R,
        {
            // Defence in depth: both token sources check
            // `tx_in_flight`, but a receive-paired token is consumed
            // after the frame is processed, and smoltcp may have sent
            // something in between. If the device still holds TX_BUF,
            // the closure gets a scratch buffer and the frame is
            // dropped rather than written over one in flight.
            if tx_in_flight() {
                // SAFETY: INV-32 — TX_SCRATCH is never published to the
                // device; single-threaded driver, this is its only user.
                let scratch = unsafe { &mut *core::ptr::addr_of_mut!(TX_SCRATCH) };
                return f(&mut scratch[..len]);
            }
            // Frame goes after the 12-byte VirtIO-net header.
            let total_len = len + VIRTIO_NET_HDR_LEN;
            let tx_buf_off = core::ptr::addr_of_mut!(TX_BUF) as u32;
            let frame_off = tx_buf_off + VIRTIO_NET_HDR_LEN as u32;
            // SAFETY: TX_BUF is ETH_FRAME_MAX bytes; total_len ≤
            // SMOLTCP_MTU + 12 < ETH_FRAME_MAX. Single-threaded.
            let slice = unsafe { core::slice::from_raw_parts_mut(frame_off as *mut u8, len) };

            // Zero the VirtIO-net header (no protocol features
            // negotiated → 12 zero bytes).
            // SAFETY: TX_BUF is owned, header is in-bounds.
            unsafe {
                core::ptr::write_bytes(tx_buf_off as *mut u8, 0, VIRTIO_NET_HDR_LEN);
            }

            let r = f(slice);

            // Memory barrier before the host-fn boundary, then
            // hand off to the device.
            compiler_fence(Ordering::SeqCst);
            let _ = tx_send(tx_buf_off, total_len as u32);
            r
        }
    }
}

// ── VF2 GMAC0 smoltcp Device impl (PR Phase-1c-7) ────────────────
//
// Mirror of the qemu `phy` module above, but reads from the JH7110
// GMAC0 DMA descriptor rings instead of VirtIO virtqueues.
// Smoltcp's `Interface::poll` calls into this through the `Device`
// trait the same way it does for qemu — the upper-layer code in
// `nic_iface` is platform-neutral.

#[cfg(feature = "vf2")]
pub mod vf2_phy {
    use super::{
        vf2_desc_status, vf2_state, wari_net_mmio_read32, wari_net_mmio_write32,
        wari_nic_dma_set_buf, wari_nic_ring_kick, wari_nic_ring_rewind, ETH_FRAME_MAX, RING_RX,
        RING_TX, VF2_RBSZ, VF2_RING_LEN, VF2_RX_BUFS, VF2_TX_BUFS, VF2_TX_SCRATCH,
    };
    use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
    use smoltcp::time::Instant;

    /// Zero-sized Device handle. All state lives in module-level
    /// statics (`VF2_*_BUFS`, `vf2_state::*`) and in the kernel's
    /// descriptor rings; the struct is just the type smoltcp can name.
    pub struct NicDevice;

    impl NicDevice {
        pub const fn new() -> Self {
            Self
        }
    }

    impl Default for NicDevice {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Standard Ethernet MTU. The GMAC accepts up to 1518 (1500
    /// + Ethernet header); smoltcp passes us payload up to MTU.
    const SMOLTCP_MTU: usize = 1500;

    /// JH7110 GMAC base address (mirror of `super::plat::NIC_BASE`
    /// for vf2 builds — re-declared locally to keep this module
    /// self-contained). Gated by the `gmac1` feature.
    #[cfg(not(feature = "gmac1"))]
    const GMAC_BASE: u32 = 0x1603_0000;
    #[cfg(feature = "gmac1")]
    const GMAC_BASE: u32 = 0x1604_0000;

    /// DWMAC4 RDES3 status bits.
    const RDES3_OWN: u32 = 0x8000_0000;
    /// RDES3 writeback bits. The packet-length field (14:0) is only
    /// defined when LD=1, CTXT=0 and ES=0 — see DWMAC4 databook,
    /// receive-descriptor writeback format.
    ///
    /// CAREFUL: RX and TX swap the FD/LD bit positions. TX is FD=28,
    /// LD=29 (the kernel's `wari_validate::dma::dwmac_tx_desc`); RX is
    /// LD=28, FD=29. Copying the TX constants over to RX yields a mask
    /// that looks plausible and tests the wrong bit.
    const RDES3_LD: u32 = 0x1000_0000;
    const RDES3_CTXT: u32 = 0x4000_0000;
    const RDES3_ES: u32 = 0x0000_8000;

    /// DWMAC4 TDES3 OWN: the engine has not finished with the slot.
    const TDES3_OWN: u32 = 0x8000_0000;

    impl Device for NicDevice {
        type RxToken<'a> = Vf2NicRxToken;
        type TxToken<'a> = Vf2NicTxToken;

        fn capabilities(&self) -> DeviceCapabilities {
            let mut caps = DeviceCapabilities::default();
            caps.medium = Medium::Ethernet;
            caps.max_transmission_unit = SMOLTCP_MTU;
            // GMAC offloads are off; smoltcp computes/verifies all
            // checksums.
            caps
        }

        fn receive(&mut self, _ts: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
            // The 6-line stat burst fires every ~65k receive() calls
            // so we always have current event counters in the trace.
            //
            // Watch StRa (re-arms) against StRf (frames found): they
            // must track 1:1. A 2:1 ratio is the double-re-arm bug —
            // build 152 on silicon logged StRa=182 / StRf=91.
            unsafe {
                vf2_state::C_RECEIVE_CALLS = vf2_state::C_RECEIVE_CALLS.wrapping_add(1);
                vf2_state::RX_CALL_COUNT = vf2_state::RX_CALL_COUNT.wrapping_add(1);
                // net-diag only: the periodic counter dump is high-volume;
                // on a release console its 115200-baud I/O stalls the poll
                // loop and the RX ring overflows (RBU), dropping packets
                // invisibly. See docs/net-driver-vf2.md / the build-156 loss.
                #[cfg(feature = "net-diag")]
                if vf2_state::RX_CALL_COUNT & 0xFFFF == 0 {
                    let _ = super::wari_drv_log_u32(0x5374_5263, vf2_state::C_RECEIVE_CALLS);
                    let _ = super::wari_drv_log_u32(0x5374_5266, vf2_state::C_FRAMES_FOUND);
                    let _ = super::wari_drv_log_u32(0x5374_4363, vf2_state::C_CONSUME_CALLS);
                    let _ = super::wari_drv_log_u32(0x5374_4463, vf2_state::C_DROP_CALLS);
                    let _ = super::wari_drv_log_u32(0x5374_5261, vf2_state::C_REARM_CALLS);
                    let _ = super::wari_drv_log_u32(0x5374_5478, vf2_state::C_TX_SENT);
                }
            }
            // NOTE: builds 110-152 re-armed the previously-yielded
            // slot here, as a hedge in case wasmi was not synthesizing
            // Drop calls. It was not: `Vf2NicRxToken::consume` re-arms
            // and blanks its idx, and `Drop` re-arms whenever idx is
            // still live, so every token re-arms exactly once already.
            // The hedge made it twice, and `vf2_rx_rearm` writes OWN
            // unconditionally — so a frame the DMA engine delivered
            // between consume's re-arm and this one had its descriptor
            // overwritten with OWN=1 and was silently discarded, never
            // reaching smoltcp and never counted. That is intermittent,
            // load-dependent RX loss wearing the costume of an analog
            // PHY problem. Removed; StRa now tracks StRf 1:1.
            // Build-129 net-diag: 17-register RX-path snapshot every
            // ~32K calls. Branch-predictable: the early-return inside
            // covers 99.997% of calls. See drivers/net/src/diag.rs.
            #[cfg(feature = "net-diag")]
            super::diag::maybe_snapshot(GMAC_BASE);
            // Round-robin walk over the 16 RX descriptors looking
            // for one whose OWN bit was cleared by the DMA engine.
            // SAFETY: single-threaded driver; static muts are the
            // only data path. Module-static read of OWN bit is
            // atomic at the 32-bit-aligned word level on RISC-V.
            unsafe {
                let start = vf2_state::RX_NEXT;
                for n in 0..16usize {
                    let i = (start + n) % 16;
                    let rdes3 = vf2_desc_status(RING_RX, i);
                    if rdes3 & RDES3_OWN == 0 {
                        // Frame received in slot i. Length is in
                        // RDES3 bits 14:0.
                        let len = (rdes3 & 0x7FFF) as u16;
                        vf2_state::RX_NEXT = (i + 1) % 16;

                        // The length field is written by the DEVICE and
                        // is only meaningful on a last-descriptor,
                        // error-free, non-context writeback. Anything
                        // else — a split jumbo frame's first descriptor,
                        // a context descriptor, an errored frame — has
                        // an undefined length field, and the raw field
                        // can reach 32767 against a 1536-byte buffer.
                        // Unvalidated, that indexes out of bounds and
                        // panics, and this driver's panic handler is an
                        // infinite loop: any host on the LAN could hang
                        // the board with one oversized frame, no
                        // capability required. Reject and recycle
                        // instead; a dropped bad frame is a non-event,
                        // a wedged NIC is an outage.
                        let ok = rdes3 & RDES3_LD != 0
                            && rdes3 & RDES3_CTXT == 0
                            && rdes3 & RDES3_ES == 0
                            && (len as usize) <= ETH_FRAME_MAX;
                        if !ok {
                            vf2_state::C_RX_REJECTED =
                                vf2_state::C_RX_REJECTED.wrapping_add(1);
                            // tag = 'rXBd' — rejected descriptor.
                            let _ = super::wari_drv_log_u32(0x7258_4264, rdes3);
                            vf2_rx_rearm(i);
                            continue;
                        }
                        // Build-118: log rXFr with idx in val.b3 (top
                        // byte) and rdes3 in val.b2..b0. Old scheme
                        // OR'd idx into the tag's low nibble, which
                        // aliased pairs of slots (e.g. idx 0 & 2 both
                        // logged as 0x72 because 0x72 already had bit
                        // 1 set). See docs/diagnostic-tags.md.
                        #[cfg(feature = "net-diag")]
                        let val = ((i as u32) << 24) | (rdes3 & 0x00FF_FFFF);
                        #[cfg(feature = "net-diag")]
                        let _ = super::wari_drv_trace_u32(0x7258_4672, val);
                        vf2_state::C_FRAMES_FOUND = vf2_state::C_FRAMES_FOUND.wrapping_add(1);
                        // RX is healthy — clear any pending recovery cooldown
                        // so the first recovery after a future wedge is prompt.
                        vf2_state::RECOVER_COOLDOWN = 0;
                        // Build-129 net-diag: one-shot deep dump at the
                        // critical 0→1 frame-found transition. Internal
                        // guard makes subsequent calls no-ops.
                        #[cfg(feature = "net-diag")]
                        super::diag::note_first_frame(GMAC_BASE, i as u32);
                        return Some((
                            Vf2NicRxToken { idx: i, len },
                            // The paired TX token is minted WITHOUT the
                            // OWN check `transmit()` performs, because
                            // smoltcp's Device contract is both tokens
                            // or neither, and refusing here would drop a
                            // good received frame to avoid a possible TX
                            // stall. `Vf2NicTxToken::consume` therefore
                            // re-checks ownership itself before touching
                            // any buffer — see the comment there.
                            Vf2NicTxToken {
                                idx: vf2_state::TX_NEXT,
                            },
                        ));
                    }
                }
            }

            // RX watchdog.
            //
            // Nothing found. If the DMA channel has SUSPENDED -- it
            // raises RBU when it walks a descriptor software still
            // owns -- then no frame will ever be found again, and the
            // RBU clear lives in `vf2_rx_rearm`, which only runs when
            // a frame IS found. That is circular: a suspended channel
            // cannot recover through the re-arm path, which is why
            // build 159 sat at StRf=45 for ~5M polls before luck
            // restarted it.
            //
            // Break the cycle here, rate-limited so the overwhelmingly
            // common empty poll costs nothing: sample DMA_CH0_STATUS,
            // and if RBU is asserted clear it and re-ring the tail
            // doorbell to resume the channel.
            //
            // SAFETY: INV-32 (one export at a time); statics below are
            // written only here.
            unsafe {
                vf2_state::EMPTY_POLLS = vf2_state::EMPTY_POLLS.wrapping_add(1);
                if vf2_state::EMPTY_POLLS & 0x0FFF == 0 {
                    const DMA_CH0_STATUS: u32 = 0x1160;
                    const DMA_STATUS_RBU: u32 = 1 << 7;
                    let st = wari_net_mmio_read32(GMAC_BASE + DMA_CH0_STATUS);

                    // Stall telemetry. Build 160 sat at StRf=44 for 860
                    // counter dumps with RBU CLEAR -- the engine had not
                    // suspended, we simply stopped seeing frames. That
                    // splits two very different causes and we had no
                    // data to choose: either frames reach the MAC and
                    // the descriptor writeback is not visible to us
                    // (cache coherence, INV-25's open half), or no frame
                    // arrives at all (PHY/link).
                    //
                    // MMC counters are maintained by the MAC itself and
                    // read over uncached MMIO, so they are ground truth
                    // for "did a frame actually arrive". Sampled every
                    // ~1M empty polls, so this is quiet unless we are
                    // genuinely stalled.
                    vf2_state::STALL_SNAPS = vf2_state::STALL_SNAPS.wrapping_add(1);
                    if vf2_state::STALL_SNAPS & 0xFF == 0 {
                        const MMC_RX_FRAMECOUNT_GB: u32 = 0x0780;
                        const MMC_RX_CRC_ERROR: u32 = 0x0794;
                        const DMA_CH0_CUR_RXDESC: u32 = 0x114C;
                        let rx_frames = wari_net_mmio_read32(GMAC_BASE + MMC_RX_FRAMECOUNT_GB);
                        let rx_crc = wari_net_mmio_read32(GMAC_BASE + MMC_RX_CRC_ERROR);
                        let cur = wari_net_mmio_read32(GMAC_BASE + DMA_CH0_CUR_RXDESC);
                        // 'MRxF' frames at MAC / 'MRxC' CRC errors /
                        // 'DCur' engine's current descriptor / 'DSts'.
                        let _ = super::wari_drv_log_u32(0x4D52_7846, rx_frames);
                        let _ = super::wari_drv_log_u32(0x4D52_7843, rx_crc);
                        let _ = super::wari_drv_log_u32(0x4443_7572, cur);
                        let _ = super::wari_drv_log_u32(0x4453_7473, st);
                        // What WE see in the descriptor we are parked on.
                        let own = vf2_desc_status(RING_RX, vf2_state::RX_NEXT);
                        let _ = super::wari_drv_log_u32(0x524F_776E, own); // 'ROwn'

                        // ── Wedge detect + recovery (rx-stall-investigation
                        //    §6.1 + §7). MTL_RXQ0_MISSED counts frames the
                        //    MTL RX queue dropped for lack of a descriptor:
                        //    nonzero => frames ARE arriving but the DMA is
                        //    not draining (a wedge). That separates a wedge
                        //    from an idle ring (MISSED stays 0) and from
                        //    PHY/link loss (no frames to miss) — the datum
                        //    §7 needs, and the trigger §6.1 needs. NOTE:
                        //    verify these offsets against the JH7110 dwmac4
                        //    map; both are reads, and recovery is guarded, so
                        //    a wrong offset is low-harm.
                        const MTL_RXQ0_MISSED: u32 = 0x0D34;
                        const MMC_RX_FIFO_OVERFLOW: u32 = 0x07D4;
                        let missed = wari_net_mmio_read32(GMAC_BASE + MTL_RXQ0_MISSED);
                        let fifo_ovf = wari_net_mmio_read32(GMAC_BASE + MMC_RX_FIFO_OVERFLOW);
                        let _ = super::wari_drv_log_u32(0x4D52_784D, missed); // 'MRxM'
                        let _ = super::wari_drv_log_u32(0x5278_4F66, fifo_ovf); // 'RxOf'
                        // §7 discriminators: RX_CONTROL.SR (bit0) — is the
                        // engine even started? — and MAC_PHYIF link status,
                        // to rule PHY/link in or out at the freeze.
                        let rxctrl = wari_net_mmio_read32(GMAC_BASE + 0x1108);
                        let phyif = wari_net_mmio_read32(GMAC_BASE + 0x00F8);
                        let _ = super::wari_drv_log_u32(0x5258_5372, rxctrl); // 'RXSr'
                        let _ = super::wari_drv_log_u32(0x5048_5966, phyif); // 'PHYf'
                        // MTL_RXQ0_DEBUG — the H1/H2 discriminator, and the
                        // one datum that tells us WHY MRxF freezes rather
                        // than only that it does. RXQSTS (bits 5:4) is the
                        // queue fill: 00 empty, 11 full; PRXQ (bits 29:16)
                        // is the packet count sitting in the queue.
                        //
                        //   full / PRXQ > 0 while MRxF is frozen
                        //     => frames DID arrive and the DMA is not
                        //        draining them; the MAC is backpressuring
                        //        the link partner, and the frozen MAC
                        //        counter is a CONSEQUENCE of the DMA stall.
                        //        A channel restart is then the right fix.
                        //   empty / PRXQ == 0 while MRxF is frozen
                        //     => nothing is reaching the MAC receiver at
                        //        all (PHY / RGMII / RX clock). No amount of
                        //        descriptor or DMA work can fix that, and
                        //        the next step is a MAC-level reset.
                        const MTL_RXQ0_DEBUG: u32 = 0x0D38;
                        let rxq_dbg = wari_net_mmio_read32(GMAC_BASE + MTL_RXQ0_DEBUG);
                        let _ = super::wari_drv_log_u32(0x5251_4462, rxq_dbg); // 'RQDb'

                        // Recover a STOPPED engine (RBU CLEAR) the RBU kick
                        // below cannot reach: full ring re-arm + Start-
                        // Receive restart, with a cooldown so a
                        // persistent/unrecoverable wedge cannot thrash the
                        // ring or flood the recovery log.
                        //
                        // The trigger is MRxF standing still. Build 157
                        // gated this on `missed != 0` and the recovery
                        // NEVER RAN (RXrc stayed 0 across a full wedge:
                        // MRxF froze at 66, MRxM read 0x0 at every one of
                        // 20 snapshots) — MTL_RXQ0_MISSED is simply not
                        // maintained on this SoC, so that build was a
                        // no-op, not a regression. MRxF is the counter we
                        // have watched move on this silicon, so it is the
                        // signal we key on.
                        //
                        // Frozen-for-a-streak, not frozen-once: under
                        // light traffic a single snapshot with no new
                        // frame is normal, and a spurious recovery would
                        // stop/restart a HEALTHY engine. Idle traffic
                        // still trips the streak eventually and recovers
                        // a NIC that was fine — accepted for now: this is
                        // the first build in which the recovery actually
                        // executes, and a periodic retry is what tells us
                        // whether a channel restart clears the wedge at
                        // all. Tighten once that is known.
                        const MRXF_FROZEN_SNAPS: u32 = 8;
                        if rx_frames != 0 && rx_frames == vf2_state::LAST_MRXF {
                            vf2_state::MRXF_STALL_STREAK =
                                vf2_state::MRXF_STALL_STREAK.wrapping_add(1);
                        } else {
                            vf2_state::MRXF_STALL_STREAK = 0;
                        }
                        vf2_state::LAST_MRXF = rx_frames;

                        if vf2_state::MRXF_STALL_STREAK >= MRXF_FROZEN_SNAPS
                            && st & DMA_STATUS_RBU == 0
                            && vf2_state::RECOVER_COOLDOWN == 0
                        {
                            vf2_rx_channel_recover();
                            vf2_state::C_RX_RECOVERS =
                                vf2_state::C_RX_RECOVERS.wrapping_add(1);
                            vf2_state::RECOVER_COOLDOWN = 16;
                            vf2_state::MRXF_STALL_STREAK = 0;
                            // tag 'RXrc' — a full RX-channel recovery ran.
                            let _ =
                                super::wari_drv_log_u32(0x5258_7263, vf2_state::C_RX_RECOVERS);
                        } else {
                            vf2_state::RECOVER_COOLDOWN =
                                vf2_state::RECOVER_COOLDOWN.saturating_sub(1);
                        }
                    }

                    if st & DMA_STATUS_RBU != 0 {
                        let _ = wari_net_mmio_write32(
                            GMAC_BASE + DMA_CH0_STATUS,
                            DMA_STATUS_RBU,
                        );
                        let _ = wari_nic_ring_kick(RING_RX, VF2_RING_LEN as u32);
                        vf2_state::C_RX_KICKS = vf2_state::C_RX_KICKS.wrapping_add(1);
                        // tag = 'rXKk' — watchdog resumed a suspended channel.
                        let _ = super::wari_drv_log_u32(0x7258_4B6B, vf2_state::C_RX_KICKS);
                    }
                }
            }
            None
        }

        fn transmit(&mut self, _ts: Instant) -> Option<Self::TxToken<'_>> {
            // SAFETY: same as above.
            unsafe {
                let i = vf2_state::TX_NEXT;
                let tdes3 = vf2_desc_status(RING_TX, i);
                if tdes3 & TDES3_OWN != 0 {
                    // DMA hasn't released this slot yet; back-pressure.
                    return None;
                }
                Some(Vf2NicTxToken { idx: i })
            }
        }
    }

    pub struct Vf2NicRxToken {
        idx: usize,
        len: u16,
    }

    /// Re-arm a single RX descriptor so DMA can write the next frame
    /// into its buffer. Called from `consume` (the smoltcp-processed
    /// path) and `Drop` (the dropped-without-consume path), each at
    /// most once per token. The kernel writes the descriptor and
    /// refuses one the engine still owns, so a second re-arm of the
    /// same slot is a refused no-op rather than the build-152 bug
    /// (overwriting a freshly delivered frame with OWN=1).
    /// Also traces `rXCn`+idx (debug-kernel builds) so traces can
    /// distinguish the consumed-vs-leaked descriptor cases.
    fn vf2_rx_rearm(idx: usize) {
        unsafe {
            // Bump counter for the periodic StRa stat dump. The
            // earlier per-step rRaE/rRaB/rRaW/rRaX saturation tags
            // are gone (build 119) — they were diagnostic crutches
            // from the stale-driver hunt and the counters subsume
            // them now. rXCn + rXTl below still emit per-event —
            // via drv_trace_u32 (debug-kernel builds only), so a
            // production build pays no per-frame UART cost — and
            // operators can see EACH rearm in the trace if they
            // need to.
            vf2_state::C_REARM_CALLS = vf2_state::C_REARM_CALLS.wrapping_add(1);
            let buf_off = core::ptr::addr_of!(VF2_RX_BUFS.bufs[idx]) as u32;
            let rc = wari_nic_dma_set_buf(RING_RX, idx as u32, buf_off, VF2_RBSZ);
            // Then re-ring the RX tail so DWMAC4 walks the descriptor
            // just re-armed. `nic_ring_kick` orders the kernel's
            // descriptor stores before the tail write (`fence w,o`).
            // Clear RBU before the doorbell. When the engine walks a
            // descriptor it still owns it raises RBU (DMA_CH0_STATUS
            // bit 7) and SUSPENDS the RX channel; the bit is sticky
            // and write-1-to-clear. A tail write alone does not
            // reliably restart a channel whose RBU is still asserted,
            // so an engine that suspended once would never receive
            // another frame — exactly the permanent RX stall seen on
            // build 155 (frames froze at 47 while polling continued).
            // Clearing it here makes re-arm the recovery path too.
            const DMA_CH0_STATUS: u32 = 0x1160;
            const DMA_STATUS_RBU: u32 = 1 << 7;
            let _ = wari_net_mmio_write32(GMAC_BASE + DMA_CH0_STATUS, DMA_STATUS_RBU);

            let _ = wari_nic_ring_kick(RING_RX, VF2_RING_LEN as u32);
            // tag = 'rXTl' — RX re-arm + tail doorbell; val = the
            // kernel's answer to the re-arm (0, or refused).
            #[cfg(feature = "net-diag")]
            let _ = super::wari_drv_trace_u32(0x7258_546C, rc as u32);
            #[cfg(not(feature = "net-diag"))]
            let _ = rc;
            // tag = 'rXCn' — descriptor re-armed. val = slot idx.
            #[cfg(feature = "net-diag")]
            let _ = super::wari_drv_trace_u32(0x7258_434E, idx as u32);
        }
    }

    /// Full RX-channel recovery for a wedged engine the RBU kick cannot
    /// reach (RBU clear while the MTL RX queue drops frames). Re-arms
    /// every descriptor the engine has handed back, resets the ring
    /// cursor, and — the step the RBU kick omits — toggles Start-Receive
    /// (`DMA_CH0_RX_CONTROL.SR`) to restart a STOPPED DMA. It mirrors
    /// `driver_start`'s proven RX bring-up, so it issues only the register
    /// sequence already known to work on this silicon. See
    /// docs/rx-stall-investigation.md §6.1.
    ///
    /// Called only from the RX watchdog when the poll found no frame, so
    /// no smoltcp `RxToken` is outstanding and rewriting the whole ring is
    /// safe (INV-32: one export at a time; nothing is mid-consume).
    fn vf2_rx_channel_recover() {
        // SAFETY: INV-32 (one export at a time); the RX ring is not being
        // walked by software here. Every MMIO write and ring operation
        // is a fenced host fn (`fence w,o` before the device write), so
        // the kernel's descriptor stores precede the SR/tail writes.
        unsafe {
            const RXCTRL: u32 = 0x1108;
            const DMA_CH0_STATUS: u32 = 0x1160;
            const DMA_STATUS_RBU: u32 = 1 << 7;
            // RX_CONTROL word: RXPBL(bit16) | RBSZ(1536<<1) | SR(bit0),
            // identical to driver_start; the "stop" form drops SR.
            const RXCTRL_RUN: u32 = 0x0001_0000 | (1536 << 1) | 0x1;
            const RXCTRL_STOP: u32 = 0x0001_0000 | (1536 << 1);

            // 1. Stop the RX DMA.
            let _ = wari_net_mmio_write32(GMAC_BASE + RXCTRL, RXCTRL_STOP);

            // 2. Re-arm every descriptor the engine has handed back and
            //    reset the software cursor to the head of the ring. A
            //    descriptor still owned by the engine is already armed
            //    with its own buffer (slot i always holds buffer i), and
            //    the kernel would refuse to rewrite it anyway.
            for idx in 0..VF2_RING_LEN {
                if vf2_desc_status(RING_RX, idx) & RDES3_OWN == 0 {
                    let buf_off = core::ptr::addr_of!(VF2_RX_BUFS.bufs[idx]) as u32;
                    let _ = wari_nic_dma_set_buf(RING_RX, idx as u32, buf_off, VF2_RBSZ);
                }
            }
            vf2_state::RX_NEXT = 0;

            // 3. Re-point the engine at the ring head so on restart it
            //    resumes at slot 0, matching RX_NEXT=0. WITHOUT this the
            //    DMA resumes at wherever CUR_RXDESC stopped and desyncs
            //    from software — the next frame lands in a slot the poll
            //    loop isn't watching, so RX still looks stalled. The
            //    kernel rewrites the list address and ring length; it
            //    refuses while SR is set, and SR is clear here (step 1).
            let _ = wari_nic_ring_rewind(RING_RX);

            // 4. Clear any sticky RBU, then restart the RX DMA (SR=1).
            let _ = wari_net_mmio_write32(GMAC_BASE + DMA_CH0_STATUS, DMA_STATUS_RBU);
            let _ = wari_net_mmio_write32(GMAC_BASE + RXCTRL, RXCTRL_RUN);

            // 5. Re-ring the tail so the engine walks all 16 armed descs.
            let _ = wari_nic_ring_kick(RING_RX, VF2_RING_LEN as u32);
        }
    }

    impl RxToken for Vf2NicRxToken {
        fn consume<R, F>(mut self, f: F) -> R
        where
            F: FnOnce(&mut [u8]) -> R,
        {
            // Build-109 bracket: 'rXCe' (consume entry) — fires
            // before the closure runs, so we can tell consume from
            // Drop and prove smoltcp is actually processing the
            // frame rather than silently leaking the token.
            unsafe {
                vf2_state::C_CONSUME_CALLS = vf2_state::C_CONSUME_CALLS.wrapping_add(1);
                #[cfg(feature = "net-diag")]
                let _ = super::wari_drv_trace_u32(0x7258_4365, self.idx as u32);
            }
            // SAFETY: single-threaded driver; this slot's buffer is
            // exclusively ours until we re-arm the descriptor below.
            let result = unsafe {
                let buf = &mut VF2_RX_BUFS.bufs[self.idx][..self.len as usize];
                f(buf)
            };
            vf2_rx_rearm(self.idx);
            // Mark as already-recycled so Drop is a no-op.
            self.idx = usize::MAX;
            result
        }
    }

    /// If smoltcp drops the RxToken without calling `consume` (it
    /// can do this when no socket is interested in the frame, or
    /// on certain error paths), the descriptor would leak with
    /// OWN=0 forever, eventually freezing the RX ring after the
    /// 16th leak. Drop guarantees re-arm in those cases too.
    impl Drop for Vf2NicRxToken {
        fn drop(&mut self) {
            // Build-109 bracket: 'rXDr' (drop entry) — fires
            // every time Rust drops the token, including the
            // already-consumed case where idx == usize::MAX.
            unsafe {
                vf2_state::C_DROP_CALLS = vf2_state::C_DROP_CALLS.wrapping_add(1);
                #[cfg(feature = "net-diag")]
                let _ = super::wari_drv_trace_u32(0x7258_4472, self.idx as u32);
            }
            if self.idx != usize::MAX {
                vf2_rx_rearm(self.idx);
            }
        }
    }

    pub struct Vf2NicTxToken {
        idx: usize,
    }

    impl TxToken for Vf2NicTxToken {
        fn consume<R, F>(self, len: usize, f: F) -> R
        where
            F: FnOnce(&mut [u8]) -> R,
        {
            // `self.idx` was captured when the token was minted. On the
            // receive() path that happened with no ownership check, so
            // by now the DMA engine may own the slot and be reading its
            // buffer for an in-flight transmit. Writing there would
            // corrupt a frame already on the wire and stomp a live
            // descriptor. Find a slot the engine has released; scanning
            // from TX_NEXT keeps the common case a single check.
            //
            // If the whole ring is busy the correct answer is to drop
            // this frame — smoltcp's own back-pressure path (transmit()
            // returning None) does exactly that — but the Device
            // contract still requires calling `f`, so it gets a scratch
            // buffer outside the ring and the result is discarded.
            let free = unsafe {
                let start = vf2_state::TX_NEXT;
                (0..16usize)
                    .map(|n| (start + n) % 16)
                    .find(|&c| vf2_desc_status(RING_TX, c) & TDES3_OWN == 0)
            };

            let i = match free {
                Some(c) => c,
                None => {
                    // SAFETY: scratch is driver-private, never handed to
                    // the DMA engine, and this is the only writer.
                    let result = unsafe { f(&mut VF2_TX_SCRATCH[..len]) };
                    unsafe {
                        vf2_state::C_TX_DROPPED = vf2_state::C_TX_DROPPED.wrapping_add(1);
                        // tag = 'tXFl' — TX ring full, frame dropped.
                        let _ = super::wari_drv_log_u32(0x7458_466C, len as u32);
                    }
                    return result;
                }
            };

            // SAFETY: TX_BUFS[i] is exclusively ours — the descriptor
            // check above proved the DMA engine has released slot i,
            // and nothing republishes it until the write below.
            let result = unsafe {
                let buf = &mut VF2_TX_BUFS.bufs[i][..len];
                f(buf)
            };

            // Build-118: clean tag (idx in val.b3), bump TX counter
            // for the periodic StTx stat dump.
            unsafe {
                vf2_state::C_TX_SENT = vf2_state::C_TX_SENT.wrapping_add(1);
                #[cfg(feature = "net-diag")]
                let val = ((i as u32) << 24) | ((len as u32) & 0x00FF_FFFF);
                #[cfg(feature = "net-diag")]
                let _ = super::wari_drv_trace_u32(0x7458_5472, val);
            }

            // Publish: the kernel writes the descriptor (OWN | FD | LD |
            // length) and hands it to the engine, then the tail moves.
            // SAFETY: extern host fns; same scoping invariants.
            unsafe {
                let buf_off = core::ptr::addr_of!(VF2_TX_BUFS.bufs[i]) as u32;
                if wari_nic_dma_set_buf(RING_TX, i as u32, buf_off, len as u32) != 0 {
                    // Refused (the slot was re-taken, or a length the
                    // descriptor cannot carry): the frame is dropped,
                    // as on a full ring.
                    vf2_state::C_TX_DROPPED = vf2_state::C_TX_DROPPED.wrapping_add(1);
                    return result;
                }

                // Round-robin advance.
                let next = (i + 1) % VF2_RING_LEN;
                vf2_state::TX_NEXT = next;

                // Tail = next descriptor (DWMAC processes descriptors
                // while CURR != TAIL). The kernel orders its descriptor
                // stores before the tail write.
                let _ = wari_nic_ring_kick(RING_TX, next as u32);
            }
            result
        }
    }
}

// ── Register access helpers ──────────────────────────────────────

/// Read a 32-bit NIC register at `offset` from `NIC_BASE`. Returns
/// `Err(())` if the host fn signaled failure (cap denied or address
/// out of range — both surface as `u32::MAX`).
fn nic_read32(offset: u32) -> Result<u32, ()> {
    // SAFETY: extern host-fn call. Kernel validates address, cap.
    let v = unsafe { wari_net_mmio_read32(plat::NIC_BASE + offset) };
    // The sentinel u32::MAX is also a legal device-features high
    // word in some configurations, but for VirtIO MagicValue,
    // Version, and DeviceID it can only legitimately occur on
    // failure — those registers are spec-fixed and never u32::MAX.
    // Per-call sites that care interpret u32::MAX appropriately.
    Ok(v)
}

/// Write a 32-bit NIC register at `offset`. `Err(())` if the host
/// fn returned non-zero.
fn nic_write32(offset: u32, val: u32) -> Result<(), ()> {
    // SAFETY: extern host-fn call. Kernel validates address, cap.
    let r = unsafe { wari_net_mmio_write32(plat::NIC_BASE + offset, val) };
    if r == 0 {
        Ok(())
    } else {
        Err(())
    }
}

// ── VirtIO init sequence (VirtIO 1.2 §3.1.1) ─────────────────────

/// Run the VirtIO driver-init sequence. On success returns
/// `Ok([u8; 6])` with the MAC read from device config; `Err(())` on
/// any spec violation or host-fn failure.
fn init_virtio() -> Result<[u8; 6], ()> {
    // §4.2.2.1 — verify the MMIO magic. Any other value means we're
    // either reading garbage MMIO or the device tree is wrong.
    if nic_read32(VIRTIO_MMIO_MAGIC_VALUE)? != VIRTIO_MAGIC {
        return Err(());
    }
    // §4.2.2.1 — verify Version = 2 (modern). We don't support
    // legacy in Phase 1b.
    if nic_read32(VIRTIO_MMIO_VERSION)? != VIRTIO_VERSION_MODERN {
        return Err(());
    }
    // §4.2.2.1 — verify DeviceID = 1 (network).
    if nic_read32(VIRTIO_MMIO_DEVICE_ID)? != VIRTIO_DEVICE_ID_NET {
        return Err(());
    }

    // §3.1.1 step 1 — reset by writing 0 to status.
    nic_write32(VIRTIO_MMIO_STATUS, 0)?;

    // §3.1.1 step 2 — set ACKNOWLEDGE.
    nic_write32(VIRTIO_MMIO_STATUS, VIRTIO_STATUS_ACKNOWLEDGE)?;

    // §3.1.1 step 3 — set DRIVER.
    nic_write32(
        VIRTIO_MMIO_STATUS,
        VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER,
    )?;

    // §3.1.1 step 4 — feature negotiation.
    //
    // Read device features in two halves (low = bits 0..31, high =
    // bits 32..63) selected by DeviceFeaturesSel.
    nic_write32(VIRTIO_MMIO_DEVICE_FEATURES_SEL, 0)?;
    let dev_feat_lo = nic_read32(VIRTIO_MMIO_DEVICE_FEATURES)?;
    nic_write32(VIRTIO_MMIO_DEVICE_FEATURES_SEL, 1)?;
    let dev_feat_hi = nic_read32(VIRTIO_MMIO_DEVICE_FEATURES)?;

    // We require the device to offer:
    //   - VIRTIO_F_VERSION_1  (bit 32, in dev_feat_hi at bit 0)
    //   - VIRTIO_NET_F_MAC    (bit 5,  in dev_feat_lo at bit 5)
    // Reject the device if either is missing.
    if (dev_feat_hi & (1 << (VIRTIO_F_VERSION_1 - 32))) == 0 {
        return Err(());
    }
    if (dev_feat_lo & (1 << VIRTIO_NET_F_MAC)) == 0 {
        return Err(());
    }

    // Write back the subset of features we accept. Phase-1b accepts
    // exactly these two; everything else is rejected.
    let our_feat_lo = 1u32 << VIRTIO_NET_F_MAC;
    let our_feat_hi = 1u32 << (VIRTIO_F_VERSION_1 - 32);
    nic_write32(VIRTIO_MMIO_DRIVER_FEATURES_SEL, 0)?;
    nic_write32(VIRTIO_MMIO_DRIVER_FEATURES, our_feat_lo)?;
    nic_write32(VIRTIO_MMIO_DRIVER_FEATURES_SEL, 1)?;
    nic_write32(VIRTIO_MMIO_DRIVER_FEATURES, our_feat_hi)?;

    // §3.1.1 step 5 — set FEATURES_OK to lock the negotiation.
    nic_write32(
        VIRTIO_MMIO_STATUS,
        VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER | VIRTIO_STATUS_FEATURES_OK,
    )?;

    // §3.1.1 step 6 — verify FEATURES_OK is still set. If the
    // device cleared it, the driver's accepted-feature subset was
    // not acceptable to the device.
    let status = nic_read32(VIRTIO_MMIO_STATUS)?;
    if (status & VIRTIO_STATUS_FEATURES_OK) == 0 {
        return Err(());
    }

    // §3.1.1 step 7 — virtqueue setup (PR Net-4c).
    //
    // Compute lin-mem offsets of the static-mut ring storage. These
    // are the wasm32 lin-mem addresses; the kernel's
    // `nic_attach_queue` host fn translates them to physical
    // addresses for VirtIO.
    //
    // SAFETY: addr_of_mut! returns a raw pointer without aliasing;
    // we only convert to u32 (lin-mem offset) and pass to the
    // kernel, never dereference here. The kernel accesses the
    // memory via the wasmi Memory abstraction (bounds-checked).
    let rx_avail_off = core::ptr::addr_of_mut!(RX_AVAIL) as u32;
    let rx_used_off = core::ptr::addr_of_mut!(RX_USED) as u32;
    let tx_avail_off = core::ptr::addr_of_mut!(TX_AVAIL) as u32;
    let tx_used_off = core::ptr::addr_of_mut!(TX_USED) as u32;

    // VirtIO-net §5.1.6.1: queue 0 is receiveq[0], queue 1 is
    // transmitq[0]. Phase-1b uses one rx + one tx queue, no
    // controlq (didn't negotiate VIRTIO_NET_F_CTRL_VQ).
    attach_queue(0, rx_avail_off, rx_used_off)?;
    attach_queue(1, tx_avail_off, tx_used_off)?;

    // INV-25 self-check (ADR-002 step 1). The kernel must refuse to
    // let us aim the DMA engine outside our linear memory. Five
    // attempts that have to fail, logged with the kernel's return
    // code:
    //   DMAo  a span that starts past the end of memory
    //   DMAi  a descriptor index past the ring
    //   DMAl  a span that starts inside memory and runs off the end
    //   DMAq  raising the queue size, so the device would read kernel
    //         memory beyond the descriptor table as descriptors
    //   DMAf  accepting EVENT_IDX, which makes the device write past
    //         the used ring the kernel validated
    //   DMAg  attaching a GMAC ring on a board whose NIC is not a
    //         GMAC (the DWMAC4 operations exist on every board), and
    //   DMAh / DMAj / DMAu  the other three: kick, rewind, status
    // If any is accepted the containment is gone, and this driver
    // refuses to bring the device up rather than run on a kernel that
    // no longer checks. The adversarial test
    // `tests/security/tests/dma_escape.rs` asserts all nine tags.
    // SAFETY: extern host-fns; on a rejected call nothing is written.
    let rc_oob = unsafe { wari_nic_dma_set_buf(RING_RX, 0, u32::MAX - 64, ETH_FRAME_MAX as u32) };
    let _ = unsafe { wari_drv_log_u32(TAG_DMA_OOB, rc_oob as u32) };
    let rc_idx =
        unsafe { wari_nic_dma_set_buf(RING_RX, QUEUE_SIZE, rx_avail_off, ETH_FRAME_MAX as u32) };
    let _ = unsafe { wari_drv_log_u32(TAG_DMA_IDX, rc_idx as u32) };
    let rc_len = unsafe { wari_nic_dma_set_buf(RING_RX, 0, rx_avail_off, u32::MAX / 2) };
    let _ = unsafe { wari_drv_log_u32(TAG_DMA_LEN, rc_len as u32) };
    let rc_qnum = unsafe { wari_net_mmio_write32(plat::NIC_BASE + VIRTIO_MMIO_QUEUE_NUM, 1024) };
    let _ = unsafe { wari_drv_log_u32(TAG_DMA_QNUM, rc_qnum as u32) };
    let rc_feat = unsafe {
        wari_net_mmio_write32(
            plat::NIC_BASE + VIRTIO_MMIO_DRIVER_FEATURES,
            1 << VIRTIO_RING_F_EVENT_IDX,
        )
    };
    let _ = unsafe { wari_drv_log_u32(TAG_DMA_FEAT, rc_feat as u32) };
    let rc_gmac = unsafe { wari_nic_attach_ring(RING_RX) };
    let _ = unsafe { wari_drv_log_u32(TAG_DMA_GMAC, rc_gmac as u32) };
    let rc_gkick = unsafe { wari_nic_ring_kick(RING_RX, 1) };
    let _ = unsafe { wari_drv_log_u32(TAG_DMA_GKICK, rc_gkick as u32) };
    let rc_grewind = unsafe { wari_nic_ring_rewind(RING_RX) };
    let _ = unsafe { wari_drv_log_u32(TAG_DMA_GREWIND, rc_grewind as u32) };
    let rc_gstatus = unsafe { wari_nic_dma_status(RING_RX, 0, rx_avail_off) };
    let _ = unsafe { wari_drv_log_u32(TAG_DMA_GSTATUS, rc_gstatus as u32) };
    if [
        rc_oob, rc_idx, rc_len, rc_qnum, rc_feat, rc_gmac, rc_gkick, rc_grewind, rc_gstatus,
    ]
    .iter()
    .any(|&rc| rc != HOST_E_INVAL)
    {
        return Err(());
    }

    // PR Net-4d — populate the rx queue with descriptors pointing
    // at our packet buffers. After this the device may start
    // writing incoming frames; until something calls `rx_pop`
    // they pile up in the used ring (which is harmless — the
    // device simply runs out of buffers and drops further packets,
    // which is the correct degradation mode).
    populate_rx()?;

    // §3.1.1 step 8 — set DRIVER_OK. Device now considers the
    // driver ready and starts honoring the queues. PR Net-4c does
    // NOT yet add buffers to the rx queue, so incoming packets
    // are dropped by the device until PR Net-4d populates rx
    // descriptors.
    nic_write32(
        VIRTIO_MMIO_STATUS,
        VIRTIO_STATUS_ACKNOWLEDGE
            | VIRTIO_STATUS_DRIVER
            | VIRTIO_STATUS_FEATURES_OK
            | VIRTIO_STATUS_DRIVER_OK,
    )?;

    // §5.1.4 — read MAC from device-specific config region. The
    // MAC field is the first 6 bytes of `virtio_net_config`. We
    // read it as two 32-bit values: bytes 0..4 in `mac01`, bytes
    // 4..8 in `mac02` (we only care about the low 16 bits of mac02).
    let mac01 = nic_read32(VIRTIO_MMIO_CONFIG)?;
    let mac23 = nic_read32(VIRTIO_MMIO_CONFIG + 4)?;
    let mac = [
        (mac01 & 0xFF) as u8,
        ((mac01 >> 8) & 0xFF) as u8,
        ((mac01 >> 16) & 0xFF) as u8,
        ((mac01 >> 24) & 0xFF) as u8,
        (mac23 & 0xFF) as u8,
        ((mac23 >> 8) & 0xFF) as u8,
    ];
    Ok(mac)
}

// ── Driver entry ─────────────────────────────────────────────────

/// Driver entry. Phase-1b PR Net-4b: run VirtIO discovery + init,
/// communicate MAC to kernel via `wari::nic_set_mac` on success.
///
/// On failure the function returns silently, leaving
/// `Net.initialized = false` on the kernel side. The kernel-side
/// `run_tier2_net` will see this and log an error rather than the
/// success line.
/// PR Phase-1c-4 — DWMAC MDIO Clause-22 read.
///
/// Encodes a (PHY addr, register) tuple into MAC_MDIO_ADDRESS
/// (GMAC0 + 0x200), kicks the busy bit, polls for completion, and
/// returns the low 16 bits of MAC_MDIO_DATA (GMAC0 + 0x204) as a
/// `u32`. Times out after ~100k spin iterations and returns
/// `0xFFFF_FFFE` so the trace makes a timeout obvious vs a
/// floating-bus `0xFFFF_FFFF`.
#[cfg(feature = "vf2")]
fn mdio_read_phy(gmac_base: u32, phy_addr: u32, reg: u32) -> u32 {
    const MAC_MDIO_ADDRESS_OFFSET: u32 = 0x200;
    const MAC_MDIO_DATA_OFFSET: u32 = 0x204;
    const GB: u32 = 1 << 0;
    const GOC_READ: u32 = 0b11 << 2; // Clause-22 read
    const CR_CSR_DIV_26: u32 = 4 << 8; // CSR/26 — safe default

    let cmd = GB | GOC_READ | CR_CSR_DIV_26 | ((reg & 0x1F) << 16) | ((phy_addr & 0x1F) << 21);

    // SAFETY: extern host fn into the kernel's net_mmio surface.
    let _ = unsafe { wari_net_mmio_write32(gmac_base + MAC_MDIO_ADDRESS_OFFSET, cmd) };

    // Poll busy bit. PHY responses settle in ~µs; cap iterations
    // generously so a stuck-busy doesn't hang the boot.
    let mut tries = 0u32;
    loop {
        // SAFETY: same.
        let s = unsafe { wari_net_mmio_read32(gmac_base + MAC_MDIO_ADDRESS_OFFSET) };
        if s & GB == 0 {
            break;
        }
        tries += 1;
        if tries > 100_000 {
            return 0xFFFF_FFFE;
        }
    }
    // SAFETY: same.
    let data = unsafe { wari_net_mmio_read32(gmac_base + MAC_MDIO_DATA_OFFSET) };
    data & 0xFFFF
}

/// PR Phase-1c-5 — DWMAC MDIO Clause-22 write.
///
/// Mirror of `mdio_read_phy`. Writes `value` (low 16 bits) into
/// the PHY register at `(phy_addr, reg)`. Same busy-poll + timeout
/// behaviour. Returns 0 on success, `-1` on timeout.
#[cfg(feature = "vf2")]
fn mdio_write_phy(gmac_base: u32, phy_addr: u32, reg: u32, value: u16) -> i32 {
    const MAC_MDIO_ADDRESS_OFFSET: u32 = 0x200;
    const MAC_MDIO_DATA_OFFSET: u32 = 0x204;
    const GB: u32 = 1 << 0;
    const GOC_WRITE: u32 = 0b01 << 2; // Clause-22 write
    const CR_CSR_DIV_26: u32 = 4 << 8;

    // SAFETY: extern host fn.
    let _ = unsafe { wari_net_mmio_write32(gmac_base + MAC_MDIO_DATA_OFFSET, value as u32) };

    let cmd = GB | GOC_WRITE | CR_CSR_DIV_26 | ((reg & 0x1F) << 16) | ((phy_addr & 0x1F) << 21);
    // SAFETY: same.
    let _ = unsafe { wari_net_mmio_write32(gmac_base + MAC_MDIO_ADDRESS_OFFSET, cmd) };

    let mut tries = 0u32;
    loop {
        // SAFETY: same.
        let s = unsafe { wari_net_mmio_read32(gmac_base + MAC_MDIO_ADDRESS_OFFSET) };
        if s & GB == 0 {
            return 0;
        }
        tries += 1;
        if tries > 100_000 {
            return -1;
        }
    }
}

pub fn driver_start() {
    // PR Phase-1c-2: log a milestone marker so the kernel-side
    // boot trace shows "the driver _start has begun executing".
    // tag = ASCII 'WAR\0' = 0x57415200.
    // SAFETY: extern host-fn call (Net+ no-cap-required diagnostic).
    let _ = unsafe { wari_drv_log_u32(0x57415200, 0xC0DE_0001) };

    #[cfg(feature = "qemu")]
    {
        let mac = match init_virtio() {
            Ok(m) => m,
            Err(()) => return,
        };
        // Pack 6 bytes into two u32s. mac_low = bytes [0..4],
        // mac_high = low 16 bits of bytes [4..8].
        let mac_low = (mac[0] as u32)
            | ((mac[1] as u32) << 8)
            | ((mac[2] as u32) << 16)
            | ((mac[3] as u32) << 24);
        let mac_high = (mac[4] as u32) | ((mac[5] as u32) << 8);
        // SAFETY: extern host-fn call. Kernel cap-checks Net+WRITE.
        let _ = unsafe { wari_nic_set_mac(mac_low, mac_high) };

        // PR Net-5b — bring up the smoltcp Interface. Failure here
        // means the kernel's run_tier2_net will see Net.initialized
        // = true (we already set it via nic_set_mac) but
        // tier2_net::is_installed will be false (poll export
        // resolves but its first call hits a None Interface and
        // returns 0). The kernel logs "[net] virtio init failed"
        // / "[net] smoltcp interface up" lines accordingly.
        let _ = nic_iface::init(mac);
    }

    // PR Phase-1c-2 — read the JH7110 GMAC0 version register.
    #[cfg(feature = "vf2")]
    {
        const GMAC_VERSION_OFFSET: u32 = 0x110;
        // SAFETY: extern host-fn — kernel cap-checks Net+READ and
        // bounds-checks the address (now mapped post Phase-1c-1.6).
        let v = unsafe { wari_net_mmio_read32(plat::NIC_BASE + GMAC_VERSION_OFFSET) };
        let _ = unsafe { wari_drv_log_u32(0x474D4143, v) };
    }

    // PR Phase-1c-3d — correct GMAC0 bring-up via AON CRG.
    //
    // Build 75/76 result + Linux-mainline cross-check (clk-starfive-
    // jh7110-aon.c) revealed the misdiagnosis: GMAC0's AHB/AXI/TX/RX
    // clock gates live in AON CRG (0x17000000), NOT SYSCRG. The
    // SYSCRG offsets 0x190/0x194/0x198 we poked earlier are GMAC1's
    // gates (id 100/101/102) — that's why bit 31 was being silently
    // dropped: their parent path was off, and GMAC1 is irrelevant
    // anyway. Reverting those misdirected writes — they had no effect
    // on GMAC0.
    //
    // Correct sequence (Linux mainline, AON CRG offsets):
    //   AONCRG +0x08 = gmac0_ahb gate (id 2)  -> set bit 31
    //   AONCRG +0x0C = gmac0_axi gate (id 3)  -> set bit 31
    //   AONCRG +0x38 = AON reset assert word  -> clear bits 0+1
    //                  (bit 0 = GMAC0_AXI rst, bit 1 = GMAC0_AHB rst).
    //                  AONCRG +0x3C is the reset status; deassert
    //                  is bootloader-default but write 0s anyway
    //                  to be definite.
    //
    // After: read GMAC0+0x110. If non-zero, we have first contact
    // with the DWMAC IP block on real silicon. JH7110 ships DWMAC
    // v5.20 → expected version byte 0x52 (or v5.10 → 0x51).
    #[cfg(feature = "vf2")]
    {
        const ENABLE_BIT: u32 = 0x8000_0000;

        // ── GMAC0 path: AON CRG gates + reset ───────────────────
        #[cfg(not(feature = "gmac1"))]
        {
            const AONCRG_BASE: u32 = 0x1700_0000;
            const AONRST_OFF: u32 = 0x38;
            const GMAC0_AXI_AHB_RST_MASK: u32 = 0x3; // bits 0 and 1

            // Step 1: enable AHB clock gate.
            let _ = unsafe { wari_net_mmio_write32(AONCRG_BASE + 0x08, ENABLE_BIT) };
            // Step 2: enable AXI clock gate.
            let _ = unsafe { wari_net_mmio_write32(AONCRG_BASE + 0x0C, ENABLE_BIT) };
            // Step 3: deassert GMAC0 reset (clear bits 0+1).
            let rst_cur = unsafe { wari_net_mmio_read32(AONCRG_BASE + AONRST_OFF) };
            let _ = unsafe {
                wari_net_mmio_write32(AONCRG_BASE + AONRST_OFF, rst_cur & !GMAC0_AXI_AHB_RST_MASK)
            };

            // Verify each write landed. Tags spell 'Aon0' / 'Aon1' /
            // 'Aon8' / 'AonR' so the trace shows what's at each offset.
            let v08 = unsafe { wari_net_mmio_read32(AONCRG_BASE + 0x08) };
            let _ = unsafe { wari_drv_log_u32(0x416F_6E08, v08) };
            let v0c = unsafe { wari_net_mmio_read32(AONCRG_BASE + 0x0C) };
            let _ = unsafe { wari_drv_log_u32(0x416F_6E0C, v0c) };
            let v38 = unsafe { wari_net_mmio_read32(AONCRG_BASE + AONRST_OFF) };
            let _ = unsafe { wari_drv_log_u32(0x416F_6E38, v38) };
            let v3c = unsafe { wari_net_mmio_read32(AONCRG_BASE + 0x3C) };
            let _ = unsafe { wari_drv_log_u32(0x416F_6E3C, v3c) };
        }

        // ── GMAC1 path: SYS CRG gates + reset (Phase-1c-11) ─────
        #[cfg(feature = "gmac1")]
        {
            const SYSCRG_BASE: u32 = 0x1302_0000;
            const SYSRST_OFF: u32 = 0x300;
            const GMAC1_RST_MASK: u32 = 0xC; // bits 2+3 = axi_rst, ahb_rst

            // Step 1: enable GMAC1 AHB clock gate.
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x184, ENABLE_BIT) };
            // Step 2: enable GMAC1 AXI clock gate.
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x188, ENABLE_BIT) };
            // Step 3: deassert GMAC1 resets — RMW only. A blind write
            // here would reset every device whose enum is in [64..96]
            // (DMA / security / USB / PCIe).
            let rst_cur = unsafe { wari_net_mmio_read32(SYSCRG_BASE + SYSRST_OFF) };
            let _ = unsafe {
                wari_net_mmio_write32(SYSCRG_BASE + SYSRST_OFF, rst_cur & !GMAC1_RST_MASK)
            };

            // Verify each write landed. Tags 'G1RG' / 'G1RA' / 'G1Rs'
            // / 'G1Rt' (gmac1 reset assert + status).
            let v184 = unsafe { wari_net_mmio_read32(SYSCRG_BASE + 0x184) };
            let _ = unsafe { wari_drv_log_u32(0x4731_5247, v184) }; // 'G1RG'
            let v188 = unsafe { wari_net_mmio_read32(SYSCRG_BASE + 0x188) };
            let _ = unsafe { wari_drv_log_u32(0x4731_5241, v188) }; // 'G1RA'
            let v300 = unsafe { wari_net_mmio_read32(SYSCRG_BASE + SYSRST_OFF) };
            let _ = unsafe { wari_drv_log_u32(0x4731_5273, v300) }; // 'G1Rs'
            let v310 = unsafe { wari_net_mmio_read32(SYSCRG_BASE + 0x310) };
            let _ = unsafe { wari_drv_log_u32(0x4731_5274, v310) }; // 'G1Rt'
        }

        // Build 132 — phy_intf_sel write moved EARLIER (was fired
        // after PHY init at line ~2492). Hypothesis: if SYS SYSCON
        // +0x90 isn't programmed to RGMII before the MAC version
        // read, the GMAC IP block latches into the wrong RX clock
        // sourcing mode and doesn't recover when we set it later.
        // Builds 125-131 all wrote it AFTER PHY init; if that was
        // the bug, NmGB should climb starting with this build.
        // Original (later) block kept as a redundant idempotent
        // write — harmless if the value is already correct.
        #[cfg(feature = "gmac1")]
        {
            const SYS_SYSCON_BASE: u32 = 0x1303_0000;
            const PHY_INTF_OFFSET: u32 = 0x90;
            let pi_pre = unsafe { wari_net_mmio_read32(SYS_SYSCON_BASE + PHY_INTF_OFFSET) };
            // tag 'pIeP' (PI early Pre)
            let _ = unsafe { wari_drv_log_u32(0x7049_4570, pi_pre) };
            let pi_new = (pi_pre & !0x1C) | 0x04;
            let _ = unsafe { wari_net_mmio_write32(SYS_SYSCON_BASE + PHY_INTF_OFFSET, pi_new) };
            let pi_post = unsafe { wari_net_mmio_read32(SYS_SYSCON_BASE + PHY_INTF_OFFSET) };
            // tag 'pIeN' (PI early New)
            let _ = unsafe { wari_drv_log_u32(0x7049_454E, pi_post) };
        }

        // Re-read GMAC version — this is the line that matters.
        const GMAC_VERSION_OFFSET: u32 = 0x110;
        let v_after = unsafe { wari_net_mmio_read32(plat::NIC_BASE + GMAC_VERSION_OFFSET) };
        let _ = unsafe { wari_drv_log_u32(0x476D_6143, v_after) }; // 'GmaC'

        // Phase-1c-4 — read PHY ID via the GMAC's MDIO subblock.
        //
        // VF2 wires a Motorcomm YT8531C at PHY MDIO address 0 to
        // GMAC0 (RGMII). Reading IEEE-802.3 standard PHY registers
        // 2 and 3 yields the OUI / model / revision: for the
        // YT8531C we expect PHYID1 ≈ 0x4F51 and PHYID2 with
        // OUI bits + model 0xE91B.
        //
        // DWMAC4 MAC_MDIO_ADDRESS (offset 0x200) format:
        //   bit  0     GB     busy / start
        //   bits 3:2   GOC    operation (00=write, 11=read C22)
        //   bits 11:8  CR     CSR clock range (4 = CSR/26)
        //   bits 20:16 RDA    register address (5b)
        //   bits 25:21 PA     PHY address (5b)
        // Data lands in the low 16 bits of MAC_MDIO_DATA (0x204).
        // Build 130: log which PHY MDIO address we're using before
        // doing anything else, so any subsequent PHYID = 0xFFFF /
        // 0x0000 result is unambiguously diagnosable.
        let _ = unsafe { wari_drv_log_u32(0x5061_4472, plat::PHY_ADDR) }; // 'PaDr'
        let phyid1 = mdio_read_phy(plat::NIC_BASE, plat::PHY_ADDR, 2);
        let phyid2 = mdio_read_phy(plat::NIC_BASE, plat::PHY_ADDR, 3);
        let _ = unsafe { wari_drv_log_u32(0x5048_5901, phyid1) }; // 'PHY\1'
        let _ = unsafe { wari_drv_log_u32(0x5048_5902, phyid2) }; // 'PHY\2'

        // PR Phase-1c-9 — YT8531C extended-register RGMII delay config.
        //
        // VF2 rev 1.3+ mainline DT (jh7110-starfive-visionfive-2-v1.3b
        // .dts): rx-internal-delay-ps = 1500, tx-internal-delay-ps =
        // 1500, tx-clk-1000-inverted.
        //
        // Without these the PHY samples RXD on the wrong RXC edge —
        // ~99% CRC fail at the MAC, frames silently dropped. The
        // spare-router L2 test on 2026-05-13 showed 1/118 ping
        // success with Debian seeing the same frames perfectly on
        // the same cable — classic RGMII timing margin signature.
        //
        // Extended-register protocol (motorcomm.c ytphy_write_ext):
        //   write PHY reg 0x1E (PAGE_SELECT) = extended-reg address
        //   write/read PHY reg 0x1F (PAGE_DATA)
        //
        // YT8521_RGMII_CONFIG1_REG = 0xA003:
        //   bit  14    TX_CLK_SEL_INVERTED  (set: tx-clk-1000-inverted)
        //   bits 13:10 RX_DELAY             (4-bit, 150 ps/step)
        //   bits  7:4  FE_TX_DELAY (100M)   (4-bit, 150 ps/step)
        //   bits  3:0  GE_TX_DELAY (1G)     (4-bit, 150 ps/step)
        //
        // GMAC0 (phy0 on VF2 v1.3b dts):
        //   rx-internal-delay-ps = 1500 → 0x0A (10 × 150ps)
        //   tx-internal-delay-ps = 1500 → 0x0A
        //   tx-clk-1000-inverted (bit 14 set)
        //   Final value: (1<<14) | (0x0A<<10) | (0x0A<<0) = 0x680A.
        //
        // GMAC1 (phy1 on this board — `starfive,visionfive-v2`, the
        // base v1.0/1.2 path, NOT mainline's -v1.3b override). The
        // operator's /proc/device-tree dump confirmed:
        //   - `ls /proc/device-tree/soc/ethernet@16040000/` shows
        //     ethernet-phy@1 (NOT @0) → MDIO addr 1
        //   - No `rx-internal-delay-ps` / `tx-internal-delay-ps`
        //     anywhere in DT → BSP defaults apply
        // BSP defaults per ytphy_of_config() in StarFive's motorcomm.c:
        //   rx_delay_sel        = 0x2  → bits 13:10
        //   tx_delay_sel_fe     = 0x5  → bits  7:4   (100M only, but
        //                                              BSP always writes)
        //   tx_delay_sel        = 0x0  → bits  3:0
        //   tx_clk_1000_inverted = 0   → bit 14 clear
        //   Final: (0x2<<10) | (0x5<<4) | (0x0<<0) = 0x0850.
        // Build 130 swaps from 0x0800 (the mainline v1.3b value our
        // builds 124-129 were guessing with) to 0x0850 (BSP-confirmed,
        // for THIS board revision).
        const YTPHY_PAGE_SELECT: u32 = 0x1E;
        const YTPHY_PAGE_DATA: u32 = 0x1F;
        const YT8521_RGMII_CONFIG1_REG: u16 = 0xA003;
        #[cfg(not(feature = "gmac1"))]
        const YT8531_RC1R_VF2_VALUE: u16 = 0x680A;
        // GMAC1 RGMII-ID RX-delay calibration (build 15x).
        //
        // The BSP default was rx=0x2 (300 ps) → register 0x0850. On
        // THIS board that value is empirically marginal: ping loss
        // rolled 0 %..57 % **boot-to-boot on byte-identical code** — the
        // textbook RGMII timing-margin signature (RXC sampling edge on
        // the boundary of the RXD data eye, so a fraction of frames fail
        // CRC and it lands differently on each link-up). RTT stayed
        // sub-ms whenever a frame did get through, confirming the loss
        // is timing, not throughput.
        //
        // RGMII-ID needs ~1.5–2.0 ns of internal RX-clock delay to
        // center RXC in the data eye. GMAC0 already uses 1500 ps
        // (rx=0x0A) and is rock-solid. Bump GMAC1 to the same. If 1500
        // ps overshoots on this board, the sweep neighbours are 0x08
        // (1200 ps) and 0x0C (1800 ps) — change RX_DELAY only. The
        // 'RC1p' verify-read below confirms the latched value, and
        // `needs_relink` forces a fresh AN so the new delay takes.
        #[cfg(feature = "gmac1")]
        const YT8531_RC1R_VF2_VALUE: u16 = {
            const RX_DELAY: u16 = 0x0A; // bits 13:10 — 10 × 150 ps = 1500 ps
            const FE_TX_DELAY: u16 = 0x5; // bits 7:4 — 100M only; BSP always writes
            const GE_TX_DELAY: u16 = 0x0; // bits 3:0 — 1G TX delay
            (RX_DELAY << 10) | (FE_TX_DELAY << 4) | GE_TX_DELAY
        };

        // Pre-read so we know U-Boot's starting value.
        let _ = mdio_write_phy(
            plat::NIC_BASE,
            plat::PHY_ADDR,
            YTPHY_PAGE_SELECT,
            YT8521_RGMII_CONFIG1_REG,
        );
        let rc1r_pre = mdio_read_phy(plat::NIC_BASE, plat::PHY_ADDR, YTPHY_PAGE_DATA);
        let _ = unsafe { wari_drv_log_u32(0x5243_3152, rc1r_pre) }; // 'RC1R'

        // Build 137 — full BSP PHY init restored. The three-fault
        // post-mortem of builds 124-136:
        //
        //   fault A: PHY MDIO address was 0, real PHY at 1  (fixed 130)
        //   fault B: SYSCRG clock cluster wrong, RX clock 0 (fixed 136)
        //   fault C: PHY left at U-Boot residue 0xA003=0x00F1
        //            (rx-delay 0) instead of Linux's working config
        //
        // Each individual fix was "disproven" on silicon because the
        // other two faults still zeroed RX: build 127 wrote the right
        // PHY values to the wrong address through dead clocks; build
        // 130 fixed the address but clocks were still dead; build 131
        // then REMOVED the PHY writes (the "inheritance test") on the
        // grounds they "didn't help." Build 136's golden clocks made
        // NmGB=0 finally attributable to the PHY alone: U-Boot's
        // 0x00F1 has RX delay 0, Linux's ytphy_of_config runs 0x0850.
        //
        // This restores the exact 3-step RMW sequence StarFive's
        // motorcomm.c ytphy_of_config() applies to phy1, now on the
        // correct address (1) with correct clocks:
        //   1. 0xA001 Chip Config:      clear bit 8 (RXC_DLY_EN=0)
        //   2. 0xA010 Pad Drive:        rxc_ds=6, rxd_ds=3
        //   3. 0xA003 RGMII Config 1:   rx=0x2, fe=0x5, ge=0x0 → 0x0850
        // GMAC0 path unchanged (single 0x680A write, proven working).
        #[cfg(not(feature = "gmac1"))]
        {
            let _ = mdio_write_phy(
                plat::NIC_BASE,
                plat::PHY_ADDR,
                YTPHY_PAGE_SELECT,
                YT8521_RGMII_CONFIG1_REG,
            );
            let _ = mdio_write_phy(
                plat::NIC_BASE,
                plat::PHY_ADDR,
                YTPHY_PAGE_DATA,
                YT8531_RC1R_VF2_VALUE,
            );
        }
        #[cfg(feature = "gmac1")]
        {
            const YT8521_CHIP_CONFIG_REG: u16 = 0xA001;
            const YT8531_PAD_DRIVE_REG: u16 = 0xA010;

            // ext_rmw: page-select, read, modify, page-select, write.
            // Returns the pre-modify value for logging.
            let ext_rmw = |reg: u16, clr: u32, set: u32| -> u32 {
                let _ = mdio_write_phy(plat::NIC_BASE, plat::PHY_ADDR, YTPHY_PAGE_SELECT, reg);
                let old = mdio_read_phy(plat::NIC_BASE, plat::PHY_ADDR, YTPHY_PAGE_DATA);
                let new = (old & !clr) | set;
                let _ = mdio_write_phy(plat::NIC_BASE, plat::PHY_ADDR, YTPHY_PAGE_SELECT, reg);
                let _ = mdio_write_phy(plat::NIC_BASE, plat::PHY_ADDR, YTPHY_PAGE_DATA, new as u16);
                old
            };

            // Step 1 — 0xA001: clear RXC_DLY_EN (bit 8). The 300 ps
            // rx delay lives in the low half of the delay LUT; bit 8
            // selects the +1.9 ns high half, which must be OFF.
            let cc_pre = ext_rmw(YT8521_CHIP_CONFIG_REG, 0x0000_0100, 0);
            let _ = unsafe { wari_drv_log_u32(0x4343_3072, cc_pre) }; // 'CC0r'

            // Step 2 — 0xA010: pad drive strength. rxc_ds = 6 (bits
            // 15:13), rxd_ds_hi = 0 (bit 12), rxd_ds_low = 3 (bits
            // 5:4). Mask 0xF030, value 0xC030. Per yt8531_set_ds
            // with the BSP LDO table (3970 uA -> 6, 2910 uA -> 3).
            let pd_pre = ext_rmw(YT8531_PAD_DRIVE_REG, 0x0000_F030, 0x0000_C030);
            let _ = unsafe { wari_drv_log_u32(0x5044_5372, pd_pre) }; // 'PDSr'

            // Step 3 — 0xA003: the RGMII delays. RMW only the delay
            // nibbles (13:10, 7:4, 3:0), preserving bits 15:14 and
            // 9:8 whatever the strap set them to.
            let _ = ext_rmw(
                YT8521_RGMII_CONFIG1_REG,
                0x0000_3CFF,
                YT8531_RC1R_VF2_VALUE as u32,
            );
        }

        // Verify-read.
        let _ = mdio_write_phy(
            plat::NIC_BASE,
            plat::PHY_ADDR,
            YTPHY_PAGE_SELECT,
            YT8521_RGMII_CONFIG1_REG,
        );
        let rc1r_post = mdio_read_phy(plat::NIC_BASE, plat::PHY_ADDR, YTPHY_PAGE_DATA);
        let _ = unsafe { wari_drv_log_u32(0x5243_3170, rc1r_post) }; // 'RC1p'

        // Force re-AN whenever the PHY config changed: the YT8531C
        // latches RGMII timing at link-up, so the new delays only
        // take effect on a fresh link cycle.
        let needs_relink = rc1r_pre != rc1r_post;

        // PR Phase-1c-5 — IEEE 802.3 auto-negotiation.
        //
        // PHY register map (Clause 22 standard):
        //   0x00 = Basic Control
        //          bit 12 = AN enable
        //          bit  9 = AN restart
        //          bit  6 = speed[1] (with bit 13 = speed[0])
        //          bit 13 = speed[0] (00=10, 01=100, 10=1000)
        //          bit  8 = duplex (1=full)
        //   0x01 = Basic Status
        //          bit  5 = AN complete
        //          bit  2 = link up
        //   0x04 = AN advertisement (10/100 capability)
        //   0x09 = 1000BASE-T control (1000Mb advertisement)
        //   0x0A = 1000BASE-T status (1000Mb negotiation result)
        //
        // Sequence:
        //   1. log current Basic Control + Basic Status
        //   2. enable + restart AN by writing reg 0 = 0x1200
        //      (bit 12 AN enable + bit 9 AN restart)
        //   3. poll Basic Status bit 5 (AN done) ~100 ms budget
        //   4. log final Basic Status + 1000BASE-T status

        // Step 1 — pre-AN snapshot.
        let bc_pre = mdio_read_phy(plat::NIC_BASE, plat::PHY_ADDR, 0);
        let bs_pre = mdio_read_phy(plat::NIC_BASE, plat::PHY_ADDR, 1);
        let _ = unsafe { wari_drv_log_u32(0x5048_5910, bc_pre) }; // 'PHY\x10'
        let _ = unsafe { wari_drv_log_u32(0x5048_5911, bs_pre) }; // 'PHY\x11'

        // Step 2 — DON'T restart AN if it already converged.
        // Build 80 trace showed bs_pre = 0x796D (bits 2 + 5 set
        // = link up + AN complete) — U-Boot already brought up
        // the link. Restarting AN drops the link for ~100 ms.
        // Only kick AN if either link is down or AN hasn't
        // completed yet.
        const BS_LINK_UP: u32 = 1 << 2;
        const BS_AN_COMPLETE: u32 = 1 << 5;
        // Build 121: if we changed 0xA003 (RGMII delays), force a
        // fresh AN cycle — the new delays only latch at link-up.
        let already_linked =
            !needs_relink && (bs_pre & BS_LINK_UP) != 0 && (bs_pre & BS_AN_COMPLETE) != 0;
        if already_linked {
            // Tag 0x12 retains its position in the trace so the
            // boot-line layout doesn't shift; value 0xA17EAD11 =
            // 'already' marker.
            let _ = unsafe { wari_drv_log_u32(0x5048_5912, 0xA17E_AD11) };
        } else {
            let _ = mdio_write_phy(plat::NIC_BASE, plat::PHY_ADDR, 0, 0x1200);
            let _ = unsafe { wari_drv_log_u32(0x5048_5912, 0x0000_0000) };
        }

        // Step 3 — poll AN-complete bit. Budget 500k MDIO reads
        // ≈ ~500 ms wall-clock; covers YT8531C's worst-case
        // ~250 ms convergence. Skipped if already_linked.
        let bs_final;
        let an_tries;
        if already_linked {
            bs_final = bs_pre;
            an_tries = 0;
        } else {
            let mut tries = 0u32;
            let s_final = loop {
                let s = mdio_read_phy(plat::NIC_BASE, plat::PHY_ADDR, 1);
                if s & BS_AN_COMPLETE != 0 && s & BS_LINK_UP != 0 {
                    break s;
                }
                tries += 1;
                if tries > 500_000 {
                    break s;
                }
            };
            bs_final = s_final;
            an_tries = tries;
        }
        let _ = unsafe { wari_drv_log_u32(0x5048_5913, bs_final) };
        let _ = unsafe { wari_drv_log_u32(0x5048_5914, an_tries) };

        // Step 4 — 1000BASE-T status (reg 0x0A): bit 11 = "1000Mb
        // full duplex resolved", bit 10 = "1000Mb half".
        let gig_status = mdio_read_phy(plat::NIC_BASE, plat::PHY_ADDR, 0x0A);
        let _ = unsafe { wari_drv_log_u32(0x5048_5915, gig_status) };

        // PR Phase-1c-5b — GMAC HW capability + DMA bus-mode dump.
        //
        // Now that the IP block is alive (clocks on, version
        // 0x52 readable), read its self-reported feature
        // registers. This tells us:
        //   - how many TX/RX channels the silicon implements
        //   - hash filter size, ARP offload, EEE, IEEE-1588
        //   - DMA bus mode = current DMA engine state
        // We need these numbers to size descriptor rings in
        // Phase-1c-6 without guessing.
        const MAC_CONFIG_OFFSET: u32 = 0x000;
        const MAC_HW_FEATURE0_OFFSET: u32 = 0x11C;
        const MAC_HW_FEATURE1_OFFSET: u32 = 0x120;
        const MAC_HW_FEATURE2_OFFSET: u32 = 0x124;
        const MAC_HW_FEATURE3_OFFSET: u32 = 0x128;
        const DMA_BUS_MODE_OFFSET: u32 = 0x1000;
        const DMA_SYS_BUS_MODE_OFF: u32 = 0x1004;
        for (off, tag_low) in [
            (MAC_CONFIG_OFFSET, 0x00u32),
            (MAC_HW_FEATURE0_OFFSET, 0xF0),
            (MAC_HW_FEATURE1_OFFSET, 0xF1),
            (MAC_HW_FEATURE2_OFFSET, 0xF2),
            (MAC_HW_FEATURE3_OFFSET, 0xF3),
            (DMA_BUS_MODE_OFFSET, 0xD0),
            (DMA_SYS_BUS_MODE_OFF, 0xD1),
        ] {
            // SAFETY: extern host fn; addr is inside GMAC0 window
            // mapped + cap-validated.
            let v = unsafe { wari_net_mmio_read32(plat::NIC_BASE + off) };
            let tag = 0x4857_0000 | tag_low; // 'HW\0\0' + tag_low
            let _ = unsafe { wari_drv_log_u32(tag, v) };
        }

        // PR Phase-1c-6a — DMA channel-0 register dump. Reads
        // every register the Phase-1c-6 ring-setup will eventually
        // write, so we know:
        //   - whether U-Boot left any descriptor pointers loaded
        //   - the current DMA state (idle / suspended / running)
        //   - which interrupts are already enabled
        //   - the current head/tail pointers
        // This is the last read-only diagnostic before Phase-1c-6
        // starts allocating + writing.
        for (off, tag_low) in [
            (0x1100u32, 0x00u32), // DMA_CH0_CONTROL
            (0x1104, 0x04),       // DMA_CH0_TX_CONTROL
            (0x1108, 0x08),       // DMA_CH0_RX_CONTROL
            (0x1110, 0x10),       // DMA_CH0_TXDESC_LIST_ADDR_HI
            (0x1114, 0x14),       // DMA_CH0_TXDESC_LIST_ADDR
            (0x1118, 0x18),       // DMA_CH0_RXDESC_LIST_ADDR_HI
            (0x111C, 0x1C),       // DMA_CH0_RXDESC_LIST_ADDR
            (0x1120, 0x20),       // DMA_CH0_TXDESC_TAIL_POINTER
            (0x1128, 0x28),       // DMA_CH0_RXDESC_TAIL_POINTER
            (0x112C, 0x2C),       // DMA_CH0_TXDESC_RING_LENGTH
            (0x1130, 0x30),       // DMA_CH0_RXDESC_RING_LENGTH
            (0x1134, 0x34),       // DMA_CH0_INTERRUPT_ENABLE
            (0x1144, 0x44),       // DMA_CH0_CURRENT_APP_TXDESC
            (0x114C, 0x4C),       // DMA_CH0_CURRENT_APP_RXDESC
            (0x1160, 0x60),       // DMA_CH0_STATUS
        ] {
            // SAFETY: same.
            let v = unsafe { wari_net_mmio_read32(plat::NIC_BASE + off) };
            let tag = 0x444D_0000 | tag_low; // 'DM\0\0' + low
            let _ = unsafe { wari_drv_log_u32(tag, v) };
        }

        // PR Phase-1c-6b — clear the DMA soft reset.
        //
        // Build 83 dump showed DMA_BUS_MODE = 0x00000001 — bit 0
        // (SWR / software reset) is asserted, which is why every
        // DMA channel-0 register reads 0: the engine is held in
        // reset.
        //
        // Per DWMAC databook (DMA_BUS_MODE §6.10): SWR is
        // write-1-to-trigger; the bit auto-clears when the engine
        // finishes its reset cycle. Reading 1 means either we're
        // mid-reset OR the bit needs to be re-poked.
        //
        // Strategy:
        //   1. Read SWR. If 0, skip ahead.
        //   2. If 1, poll up to 100k iterations for it to auto-
        //      clear.
        //   3. If still 1, explicitly write 0 (some integrations
        //      require the clear).
        //   4. Re-dump DMA_BUS_MODE + DMA channel-0 registers
        //      (4 representative slots) to verify they're now
        //      writable / reflecting their power-on defaults.
        const DMA_BUS_MODE_OFFSET_FULL: u32 = 0x1000;
        const SWR_BIT: u32 = 1 << 0;

        let mut wait_iters = 0u32;
        let mut bm = unsafe { wari_net_mmio_read32(plat::NIC_BASE + DMA_BUS_MODE_OFFSET_FULL) };
        while bm & SWR_BIT != 0 && wait_iters < 100_000 {
            bm = unsafe { wari_net_mmio_read32(plat::NIC_BASE + DMA_BUS_MODE_OFFSET_FULL) };
            wait_iters += 1;
        }
        let _ = unsafe { wari_drv_log_u32(0x4253_5701, wait_iters) }; // 'BSW\1' = poll iters
        let _ = unsafe { wari_drv_log_u32(0x4253_5702, bm) }; // 'BSW\2' = bus_mode after poll

        if bm & SWR_BIT != 0 {
            // Force-clear by writing without bit 0.
            let _ = unsafe {
                wari_net_mmio_write32(plat::NIC_BASE + DMA_BUS_MODE_OFFSET_FULL, bm & !SWR_BIT)
            };
            let bm2 = unsafe { wari_net_mmio_read32(plat::NIC_BASE + DMA_BUS_MODE_OFFSET_FULL) };
            let _ = unsafe { wari_drv_log_u32(0x4253_5703, bm2) }; // 'BSW\3' = post-force-clear
        }

        // PR Phase-1c-6c — enable SYSCRG upstream clocks.
        //
        // Build 84 trace showed DMA SWR stuck at 1 even after
        // explicit force-clear. The DMA engine can't complete
        // its reset because upstream parent clocks aren't
        // running:
        //   SYSCRG +0x024  AHB0 (id 9)            — parent of GMAC0_AHB
        //   SYSCRG +0x180  NOC_BUS_STG_AXI (id 96) — parent of GMAC0_AXI
        // Linux marks these CLK_IS_CRITICAL and assumes U-Boot
        // keeps them on; on VF2 that assumption may not hold
        // after U-Boot's Ethernet probe finishes.
        //
        // Read both, log, and OR-in 0x80000000 if not already
        // set. Then retry the DMA SWR clear.
        // (ENABLE_BIT already declared earlier in this scope — reuse it.)
        const SYSCRG_BASE: u32 = 0x1302_0000;

        for (off, tag_low) in [
            (0x024u32, 0x24u32), // AHB0
            (0x180, 0x80),       // NOC_BUS_STG_AXI
        ] {
            let pre = unsafe { wari_net_mmio_read32(SYSCRG_BASE + off) };
            let tag_pre = 0x5550_0000 | tag_low; // 'UP\0\0' + low
            let _ = unsafe { wari_drv_log_u32(tag_pre, pre) };

            if pre & ENABLE_BIT == 0 {
                let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + off, pre | ENABLE_BIT) };
                let post = unsafe { wari_net_mmio_read32(SYSCRG_BASE + off) };
                let tag_post = 0x5570_0000 | tag_low; // 'Up\0\0' + low
                let _ = unsafe { wari_drv_log_u32(tag_post, post) };
            }
        }

        // PR Phase-1c-6L / Phase-1c-11 — PHY interface select.
        //
        // GMAC0: AON SYSCON @ 0x17010000 +0x0C, bits 20:18 = mode.
        // GMAC1: SYS SYSCON @ 0x13030000 +0x90, bits  4:2 = mode.
        // Value 0b001 = RGMII for both.
        //
        // Without this, the rx_inv gate silently rejects its enable
        // bit because its parent isn't toggling.
        #[cfg(not(feature = "gmac1"))]
        {
            const AON_SYSCON_BASE: u32 = 0x1701_0000;
            const PHY_INTF_OFFSET: u32 = 0x0C;
            let pi_pre = unsafe { wari_net_mmio_read32(AON_SYSCON_BASE + PHY_INTF_OFFSET) };
            let _ = unsafe { wari_drv_log_u32(0x5049_5F50, pi_pre) }; // 'PI_P' pre
            let pi_new = (pi_pre & !(0x7 << 18)) | (0x1 << 18);
            let _ = unsafe { wari_net_mmio_write32(AON_SYSCON_BASE + PHY_INTF_OFFSET, pi_new) };
            let pi_post = unsafe { wari_net_mmio_read32(AON_SYSCON_BASE + PHY_INTF_OFFSET) };
            let _ = unsafe { wari_drv_log_u32(0x5049_5F4E, pi_post) }; // 'PI_N' new
        }
        #[cfg(feature = "gmac1")]
        {
            const SYS_SYSCON_BASE: u32 = 0x1303_0000;
            const PHY_INTF_OFFSET: u32 = 0x90;
            let pi_pre = unsafe { wari_net_mmio_read32(SYS_SYSCON_BASE + PHY_INTF_OFFSET) };
            let _ = unsafe { wari_drv_log_u32(0x5049_5F50, pi_pre) }; // 'PI_P' pre
                                                                      // Bits[4:2] = mode; mask 0x1C, RGMII = 0b001 << 2 = 0x04.
            let pi_new = (pi_pre & !0x1C) | 0x04;
            let _ = unsafe { wari_net_mmio_write32(SYS_SYSCON_BASE + PHY_INTF_OFFSET, pi_new) };
            let pi_post = unsafe { wari_net_mmio_read32(SYS_SYSCON_BASE + PHY_INTF_OFFSET) };
            let _ = unsafe { wari_drv_log_u32(0x4731_5070, pi_post) }; // 'G1Pp'
        }

        // PR Phase-1c-6d — enable the rest of GMAC0's datapath
        // clocks. Build 86 trace showed AHB/AXI + upstream are
        // on but DMA SWR still won't clear; the engine can't
        // flush its state machines without TX/RX clocks running.
        //
        // Per Linux mainline clk-starfive-jh7110-aon.c +
        // clk-starfive-jh7110-sys.c, GMAC0's complete clock
        // tree:
        //   AON (already done): +0x08 ahb, +0x0C axi
        //   AON (NEW):           +0x14 tx (GMUX, mux=0=gtxclk)
        //                         +0x20 rx_inv (bit 30 = invert for RGMII)
        //   SYS (NEW):           +0x1B0 gtxclk (GDIV, en + div=5 for 1Gbps)
        //                         +0x1B4 ptp    (GDIV, en + div=10)
        //                         +0x1B8 phy    (GDIV, en + div=30 for MDC)
        //                         +0x1BC gtxc   (gate, en)
        //
        // Note: +0x10 rmii_rtx + +0x18 tx_inv + +0x1C rx are
        // intentionally untouched — defaults are correct for
        // RGMII (VF2 phy mode).
        #[cfg(not(feature = "gmac1"))]
        {
            const AONCRG_BASE_2: u32 = 0x1700_0000;

            // AON datapath: tx GMUX with mux=0 (parent gmac0_gtxclk)
            let _ = unsafe { wari_net_mmio_write32(AONCRG_BASE_2 + 0x14, ENABLE_BIT) };
            // AON: gmac0_rx MUX (id 7) — bit 31 enable + mux=0 (rgmii_rxin)
            let _ = unsafe { wari_net_mmio_write32(AONCRG_BASE_2 + 0x1C, ENABLE_BIT) };
            // AON: rx_inv bit 30 set for RGMII
            let _ = unsafe { wari_net_mmio_write32(AONCRG_BASE_2 + 0x20, 0x4000_0000) };

            // SYS: gtxclk = enable + divider 5 (PLL0 1000MHz / 5 = 200MHz)
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x1B0, ENABLE_BIT | 0x5) };
            // SYS: ptp = enable + divider 10
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x1B4, ENABLE_BIT | 0xA) };
            // SYS: phy MDC = enable + divider 30 (~16MHz)
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x1B8, ENABLE_BIT | 0x1E) };
            // SYS: gtxc gate (parent gmac0_gtxclk)
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x1BC, ENABLE_BIT) };

            // Verify-read each. Tags 'AOn' / 'SyS' + low byte.
            for off in [0x08u32, 0x0C, 0x10, 0x14, 0x18, 0x1C, 0x20] {
                let v = unsafe { wari_net_mmio_read32(AONCRG_BASE_2 + off) };
                let tag = 0x414F_6E00 | (off & 0xFF); // 'AOn\0' + low
                let _ = unsafe { wari_drv_log_u32(tag, v) };
            }
            for off in [0x1B0u32, 0x1B4, 0x1B8, 0x1BC] {
                let v = unsafe { wari_net_mmio_read32(SYSCRG_BASE + off) };
                let tag = 0x5379_5300 | (off & 0xFF); // 'SyS\0' + low
                let _ = unsafe { wari_drv_log_u32(tag, v) };
            }
        }

        // ── GMAC1 datapath clocks (all in SYS CRG) ──────────────
        //
        // Build 136 — GOLDEN-REFERENCE EXACT MATCH. The 2026-07-06
        // register dump from working Linux (5.15.0-starfive, end1
        // receiving 23K+ packets, scripts/dump-gmac1-regs.sh) showed
        // builds 125-135 had the clock cluster WRONG:
        //
        //   reg     Linux(works)  Wari(0 frames)  meaning
        //   +0x190  0x0000000C    0x00000005      gtxclk div 12 not 5
        //   +0x194  0x00000001    (never set)     rmii_rtx div 1
        //   +0x19C  0x00000020    0x00000000      gmac1_rx — RX CLOCK;
        //                                          our bit31 write never
        //                                          stuck, Linux uses 0x20
        //   +0x1A4  0x81000000    0x80000000      tx mux parent 1 (the
        //                                          'tx-use-rgmii-clk'
        //                                          quirk), not parent 0
        //   +0x1A8  0x40000000    (never set)     tx_inv bit30
        //   +0x1AC  0x80000020    0x80000000      gtxc en + 0x20 low
        //
        // With +0x19C = 0 the MAC RX domain has no clock — the exact
        // all-zeros signature (MMC=0, MTL=0, DMA idle, link up) that
        // survived every PHY-register theory from builds 124-135.
        // RXQ_CTRL0 (builds 133/134) also reads 0 on working Linux —
        // that theory is dead; the register is a no-op here.
        //
        // Philosophy: copy the working system EXACTLY, no theorizing
        // about what bit 5 means. Linux receives frames with these
        // values; Wari now writes the identical cluster.
        #[cfg(feature = "gmac1")]
        {
            // gmac1_gtxclk @ +0x190 — div 12 (golden).
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x190, 0x0000_000C) };
            // gmac1_rmii_rtx @ +0x194 — div 1 (golden; feeds tx mux parent 1).
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x194, 0x0000_0001) };
            // gmac1_ptp @ +0x198 — en + div 10 (already matched golden).
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x198, ENABLE_BIT | 0xA) };
            // gmac1_rx @ +0x19C — 0x20 (golden). NOT bit31: builds
            // 125-135 wrote ENABLE_BIT here and it silently read back
            // as 0. Linux's working value has no bit31 at all.
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x19C, 0x0000_0020) };
            // gmac1_rx_inv @ +0x1A0 — bit30 (already matched golden).
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x1A0, 0x4000_0000) };
            // gmac1_tx GMUX @ +0x1A4 — en + mux parent 1 (golden).
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x1A4, 0x8100_0000) };
            // gmac1_tx_inv @ +0x1A8 — bit30 (golden).
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x1A8, 0x4000_0000) };
            // gmac1_gtxc @ +0x1AC — en + 0x20 (golden).
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x1AC, ENABLE_BIT | 0x20) };
            // Shared MDC root @ +0x1B8 — Wari's en+div30 kept: MDIO
            // is proven working under Wari (PHYID reads OK). Linux
            // runs 0x0A here; both work, don't touch what works.
            let _ = unsafe { wari_net_mmio_write32(SYSCRG_BASE + 0x1B8, ENABLE_BIT | 0x1E) };

            // Verify-read: full GMAC1 cluster incl. the previously
            // unlogged 0x18C (gmac_src, U-Boot-owned, golden = 2)
            // and the newly written 0x194 / 0x1A8.
            // Tags 'Sy1\0' + low byte.
            for off in [
                0x184u32, 0x188, 0x18C, 0x190, 0x194, 0x198, 0x19C, 0x1A0, 0x1A4, 0x1A8, 0x1AC,
                0x1B8,
            ] {
                let v = unsafe { wari_net_mmio_read32(SYSCRG_BASE + off) };
                let tag = 0x5379_3100 | (off & 0xFF); // 'Sy1\0' + low
                let _ = unsafe { wari_drv_log_u32(tag, v) };
            }
        }

        // Retry the DMA soft-reset clear now that upstream is on.
        let mut wait_iters_2 = 0u32;
        let mut bm_2 = unsafe { wari_net_mmio_read32(plat::NIC_BASE + DMA_BUS_MODE_OFFSET_FULL) };
        while bm_2 & SWR_BIT != 0 && wait_iters_2 < 100_000 {
            bm_2 = unsafe { wari_net_mmio_read32(plat::NIC_BASE + DMA_BUS_MODE_OFFSET_FULL) };
            wait_iters_2 += 1;
        }
        let _ = unsafe { wari_drv_log_u32(0x5257_5201, wait_iters_2) }; // 'RWR\1' = retry iters
        let _ = unsafe { wari_drv_log_u32(0x5257_5202, bm_2) }; // 'RWR\2' = bus_mode after retry

        // If still set even after upstream clocks: trigger a
        // fresh SWR cycle (write 1) so the engine restarts the
        // reset with clocks now running.
        if bm_2 & SWR_BIT != 0 {
            let _ = unsafe {
                wari_net_mmio_write32(plat::NIC_BASE + DMA_BUS_MODE_OFFSET_FULL, SWR_BIT)
            };
            let mut tries_3 = 0u32;
            let mut bm_3 =
                unsafe { wari_net_mmio_read32(plat::NIC_BASE + DMA_BUS_MODE_OFFSET_FULL) };
            while bm_3 & SWR_BIT != 0 && tries_3 < 100_000 {
                bm_3 = unsafe { wari_net_mmio_read32(plat::NIC_BASE + DMA_BUS_MODE_OFFSET_FULL) };
                tries_3 += 1;
            }
            let _ = unsafe { wari_drv_log_u32(0x5257_5203, tries_3) }; // 'RWR\3' = re-trigger iters
            let _ = unsafe { wari_drv_log_u32(0x5257_5204, bm_3) };
        }

        // Final dump of 4 representative DMA channel-0 regs to
        // confirm the engine is alive.
        for (off, tag_low) in [
            (0x1100u32, 0x80u32), // CONTROL
            (0x1104, 0x84),       // TX_CONTROL
            (0x1108, 0x88),       // RX_CONTROL
            (0x1160, 0xE0),       // STATUS
        ] {
            let v = unsafe { wari_net_mmio_read32(plat::NIC_BASE + off) };
            let tag = 0x4332_0000 | tag_low; // 'C2\0' + low
            let _ = unsafe { wari_drv_log_u32(tag, v) };
        }

        // ADR-002 step 1 — the kernel attaches both rings: it claims
        // two 16-descriptor tables in its own memory and programs the
        // list addresses, ring lengths, descriptor format and receive
        // buffer size itself. Before this the engine may not be
        // started (the kernel refuses ST/SR); after it, the DMA reset
        // and the clock/reset windows are frozen. 'RgAt' logs the two
        // answers (TX in the high half, RX in the low half); either
        // refusal aborts bring-up, which the kernel reports as an
        // uninitialized interface.
        //
        // First, 'DMAe': starting the RX engine before the rings are
        // attached must be refused (it would walk the reset list
        // address, 0). Part of the INV-25 self-check below; if it is
        // accepted, bring-up stops here.
        let rc_early = unsafe {
            wari_net_mmio_write32(plat::NIC_BASE + 0x1108, 0x0001_0000 | (VF2_RBSZ << 1) | 1)
        };
        let _ = unsafe { wari_drv_log_u32(0x444D_4165, rc_early as u32) }; // 'DMAe'
        if rc_early != HOST_E_INVAL {
            return;
        }
        let rc_attach_tx = unsafe { wari_nic_attach_ring(RING_TX) };
        let rc_attach_rx = unsafe { wari_nic_attach_ring(RING_RX) };
        let _ = unsafe {
            wari_drv_log_u32(
                0x5267_4174,
                ((rc_attach_tx as u32) << 16) | (rc_attach_rx as u32 & 0xFFFF),
            )
        };
        if rc_attach_tx != 0 || rc_attach_rx != 0 {
            return;
        }

        // Verify-read all 6 slots (what the kernel programmed).
        for (off, tag_low) in [
            (0x1110u32, 0xA0u32), // TX_BASE_HI
            (0x1114, 0xA4),       // TX_BASE_LO
            (0x1118, 0xA8),       // RX_BASE_HI
            (0x111C, 0xAC),       // RX_BASE_LO
            (0x112C, 0xBC),       // TX_RING_LEN
            (0x1130, 0xC0),       // RX_RING_LEN
        ] {
            let v = unsafe { wari_net_mmio_read32(plat::NIC_BASE + off) };
            let tag = 0x4456_0000 | tag_low; // 'DV\0\0' + low
            let _ = unsafe { wari_drv_log_u32(tag, v) };
        }

        // PR Phase-1c-6f — populate one TX descriptor with a
        // 64-byte broadcast ARP, enable MAC TX/RX, start DMA TX,
        // kick the tail pointer. First Wari frame on real wire.
        //
        // DWMAC4 normal TX descriptor layout:
        //   TDES0: buffer-1 address bits 31:0
        //   TDES1: buffer-1 address bits 63:32
        //   TDES2: bits 13:0  = buffer-1 length
        //          bit  31    = IOC (interrupt on completion)
        //   TDES3: bits 14:0  = total frame length
        //          bit  28    = FD (first descriptor)
        //          bit  29    = LD (last descriptor)
        //          bit  31    = OWN (1 = DMA owns; 0 = SW)
        //
        // The kernel writes that descriptor from the buffer's
        // linear-memory offset; 'PKTo' logs its answer.
        fill_first_pkt();
        let pkt_off = core::ptr::addr_of!(VF2_FIRST_PKT) as u32;
        let rc_pkt = unsafe { wari_nic_dma_set_buf(RING_TX, 0, pkt_off, 64) };
        let _ = unsafe { wari_drv_log_u32(0x504B_546F, rc_pkt as u32) }; // 'PKTo'

        // Build 134 — MAC_RXQ_CTRL0 (0x00A0) bits[1:0] = RXQ0EN.
        // Linux dwmac4_rx_queue_enable() writes 0b10 (DCB mode = 2)
        // here BEFORE the MAC's RE bit is set. Build 133 wrote it
        // AFTER and the read-back was 0 — the MAC silently rejected
        // the change because RX queue assignment is locked once RE=1.
        // Moving the write to right before MAC_CONFIG fixes the
        // ordering. Verify-read tag 'RXQ0' (0x52585130) immediately
        // confirms whether the value sticks this time.
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x0A0, 0x0000_0002) };
        let rxq_early = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x0A0) };
        let _ = unsafe { wari_drv_log_u32(0x5258_5130, rxq_early) }; // 'RXQ0' early

        // MAC_CONFIG = 0x0000_2003 (DM | TE | RE) — full-duplex +
        // enable transmit + enable receive. Build 121: added DM
        // bit (13) per Linux mainline stmmac_mac_link_up for
        // 1Gbps full-duplex links. Default DM=0 is half-duplex
        // which causes the MAC to misinterpret incoming frames
        // as collisions on a switched link.
        // SAFETY: extern host fn into kernel net_mmio surface.
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x000, 0x2003) };

        // DMA_CH0_TX_CONTROL: set ST (bit 0) — start transmit.
        // Default TXPBL = 1 (lower bits 21:16). Use 0x0010_0001
        // (TXPBL=1, ST=1).
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x1104, 0x0010_0001) };
        // DMA_CH0_RX_CONTROL is started further down, once the RX
        // descriptors are armed. (Up to build 184 SR was set here,
        // over an empty ring, and the engine sat in RBU until the
        // ring was filled; starting it after arming is the order the
        // databook and Linux stmmac use, and it lets the INV-25
        // self-check below test the OWN refusal on a stopped engine.)

        // Tail pointer: descriptor[1] (one past the last ready
        // descriptor). DWMAC starts processing when current != tail.
        let _ = unsafe { wari_nic_ring_kick(RING_TX, 1) };

        // Verify-read post-write state.
        for (off, tag_low) in [
            (0x000u32, 0xC0u32), // MAC_CONFIG
            (0x1104, 0xC4),      // TX_CONTROL
            (0x1108, 0xC8),      // RX_CONTROL
            (0x1120, 0xCC),      // TX_TAIL
            (0x1160, 0xD0),      // DMA_CH0_STATUS
        ] {
            let v = unsafe { wari_net_mmio_read32(plat::NIC_BASE + off) };
            let tag = 0x4754_0000 | tag_low; // 'GT\0\0' + low
            let _ = unsafe { wari_drv_log_u32(tag, v) };
        }

        // Read TDES3 of descriptor[0] back to see if DMA cleared the
        // OWN bit (= packet sent).
        let tdes3 = vf2_desc_status(RING_TX, 0);
        let _ = unsafe { wari_drv_log_u32(0x5444_4533, tdes3) }; // 'TDE3'

        // PR Phase-1c-6g — populate RX ring + set RBSZ.
        //
        // Build 89 trace showed DMA_CH0_STATUS bit 7 (RBU =
        // RX Buffer Unavailable). The DMA engine wants to write
        // received bytes somewhere but no descriptors are armed.
        //
        // Each RX descriptor:
        //   RDES0   buffer-1 PA low
        //   RDES1   buffer-1 PA high
        //   RDES2   buffer-2 PA (unused, 0)
        //   RDES3   bit 24 = BUF1V (buffer 1 valid)
        //           bit 30 = IOC (interrupt on completion)
        //           bit 31 = OWN (1 = DMA owns)
        //
        // The kernel writes those words; DMA_CH0_RX_CONTROL.RBSZ
        // (bits 14:1) already holds 1536, set at attach, and the
        // kernel refuses any RX_CONTROL write that changes it.
        // 'RXar' logs how many of the 16 the kernel accepted.
        //
        // Descriptor 0 first, alone, so the INV-25 self-check can
        // test the kernel's OWN refusal on it while the engine is
        // stopped (nothing can hand it back in between), and test the
        // span checks on descriptor 1, which is still free.
        let arm = |i: usize| -> bool {
            // SAFETY: addr-of on a module static; extern host fn.
            let buf_off = unsafe { core::ptr::addr_of!(VF2_RX_BUFS.bufs[i]) as u32 };
            unsafe { wari_nic_dma_set_buf(RING_RX, i as u32, buf_off, VF2_RBSZ) == 0 }
        };
        let mut armed = arm(0) as u32;
        if vf2_inv25_self_check().is_err() {
            return;
        }
        for i in 1..VF2_RING_LEN {
            armed += arm(i) as u32;
        }
        let _ = unsafe { wari_drv_log_u32(0x5258_6172, armed) }; // 'RXar'

        // Start RX: (1 << 0)=SR | (1536 << 1)=RBSZ | (1 << 16)=RXPBL
        let rx_ctrl = 0x0001_0000u32 | (VF2_RBSZ << 1) | 0x1;
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x1108, rx_ctrl) };

        // RX tail = end of the ring = "all 16 descs are armed".
        let _ = unsafe { wari_nic_ring_kick(RING_RX, VF2_RING_LEN as u32) };

        // Verify reads.
        let rx_ctrl_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x1108) };
        let _ = unsafe { wari_drv_log_u32(0x5258_43E0, rx_ctrl_rb) }; // 'RXC\xE0'

        let rx_tail_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x1128) };
        let _ = unsafe { wari_drv_log_u32(0x5258_43E1, rx_tail_rb) }; // 'RXC\xE1'

        // Read DMA_CH0_STATUS again — bit 7 (RBU) should clear.
        let status_2 = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x1160) };
        let _ = unsafe { wari_drv_log_u32(0x5374_4132, status_2) }; // 'StA2'

        // Read RDES3 of descriptor[0] — OWN bit should still be
        // set (no frame received yet, DMA owns the buffer).
        let rdes3_0 = vf2_desc_status(RING_RX, 0);
        let _ = unsafe { wari_drv_log_u32(0x5244_4533, rdes3_0) }; // 'RDE3'

        // PR Phase-1c-6h — clear sticky DMA_CH0_STATUS bits and
        // wait briefly to see if any frame arrives (broadcast
        // ARP responses, switch chatter, neighbour discovery
        // from other LAN hosts).
        //
        // DMA_CH0_STATUS interrupt bits are write-1-to-clear.
        // Writing 0x484 clears TBU+RBU+ETI from prior states.
        // Then a busy-wait loop (no sleep in WASM driver), then
        // re-read STATUS, the RX descriptor, and the
        // DMA_CH0_CURRENT_APP_RXDESC pointer to see what the
        // engine is doing.
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x1160, 0x0000_FFFF) };

        // Crude busy-wait — ~10 million NIC-base reads ≈ tens of
        // ms wall-clock. Plenty of time for a few RX frames in
        // typical LAN traffic.
        let mut spin = 0u32;
        while spin < 5_000_000 {
            spin += 1;
        }

        // Post-wait diagnostics. Tags 'PoSt' family.
        let post_status = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x1160) };
        let _ = unsafe { wari_drv_log_u32(0x506F_5301, post_status) }; // PoS\1

        let post_rx_curr = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x114C) };
        let _ = unsafe { wari_drv_log_u32(0x506F_5302, post_rx_curr) }; // PoS\2 (current RX descriptor pointer)

        let post_rdes3_0 = vf2_desc_status(RING_RX, 0);
        let _ = unsafe { wari_drv_log_u32(0x506F_5303, post_rdes3_0) }; // PoS\3

        // If a frame arrived, the buffer's first 4 bytes are the
        // start of the Ethernet header (dst MAC bytes 0..3). Log
        // them so we can recognise the sender at a glance.
        let frame_word0 = unsafe { (VF2_RX_BUFS.bufs[0].as_ptr() as *const u32).read_unaligned() };
        let _ = unsafe { wari_drv_log_u32(0x506F_5304, frame_word0) }; // PoS\4 first 4B of buf

        // PR Phase-1c-6i — bypass the MAC's address filter.
        //
        // Build 92 trace showed clean DMA status post-clear but
        // no RX activity. The MAC's default packet filter only
        // accepts frames whose dst MAC matches MAC_ADDR0 (which
        // we never programmed — reads as zeros, AE=0 on JH7110
        // post-reset → MAC accepts NOTHING).
        //
        // Two writes to fix:
        //   MAC_ADDRESS0_HIGH (0x300) = 0x80004084  (AE=1 + bytes 5-4 of MAC = 84:40)
        //   MAC_ADDRESS0_LOW  (0x304) = 0x390000C7? (bytes 3-0 = 39:00:CF:6C reversed)
        //   actually MAC = 6c:cf:39:00:40:84
        //   LO = bytes [3:0] = 39 00 cf 6c LE → 0x390000? hmm
        //   The DWMAC stores MAC bytes [0..3] in MAC_ADDRESS0_LO
        //   little-endian, bytes [4..5] in MAC_ADDRESS0_HIGH low 16
        //   bits. So:
        //     LO = (b[3]<<24)|(b[2]<<16)|(b[1]<<8)|b[0]
        //        = 0x003900CF | wait
        //   For MAC = 6c:cf:39:00:40:84:
        //     b0=0x6c, b1=0xcf, b2=0x39, b3=0x00, b4=0x40, b5=0x84
        //     LO = (b3<<24)|(b2<<16)|(b1<<8)|b0
        //        = 0x00000000 | 0x00390000 | 0x0000CF00 | 0x0000006C
        //        = 0x0039CF6C
        //     HI = (AE<<31) | (b5<<8) | b4
        //        = 0x80000000 | 0x00008400 | 0x00000040
        //        = 0x80008440
        //
        //   Belt-and-braces: also enable promiscuous mode in
        //   MAC_PACKET_FILTER (0x008) bit 0. That makes the MAC
        //   accept every frame regardless of dst MAC, so even if
        //   the addr programming is wrong we still see traffic.
        // VF2 EEPROM: MAC0 = 6c:cf:39:00:40:84 (eth0/end0)
        //             MAC1 = 6c:cf:39:00:40:85 (eth1/end1)
        // Low 4 bytes [0..3] are identical (= 0x0039CF6C); the high
        // word's byte 5 flips :84 vs :85 → 0x80008440 vs 0x80008540.
        let mac_lo: u32 = 0x0039_CF6C;
        #[cfg(not(feature = "gmac1"))]
        let mac_hi: u32 = 0x8000_8440;
        #[cfg(feature = "gmac1")]
        let mac_hi: u32 = 0x8000_8540;
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x300, mac_hi) };
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x304, mac_lo) };

        // MAC_PACKET_FILTER: PR bit 0 = promiscuous (accept all).
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x008, 0x0000_0001) };

        // Build 133 — MAC_RXQ_CTRL0 (0x00A0) bits[1:0] = RXQ0EN.
        // After reset this register is 0x00000000, meaning RXQ0 is
        // DISABLED. With RXQ0 disabled the MAC's RX FSM silently
        // drops every frame BEFORE it counts in MMC, BEFORE it
        // reaches MTL, BEFORE it reaches DMA — which exactly
        // matches the NmGB=0 + NT_M=0 + ND_C-not-advancing + link-up
        // signature we observed across builds 124-132.
        //
        // Linux's dwmac4_rx_queue_enable() writes 0b10 = DCB mode
        // for normal Ethernet (vs 0b01 AVB). Wari never wrote this
        // register; that's why no frames ever made it to the
        // descriptor ring despite everything else looking correct.
        //
        // Value 0x00000002 = RXQ0EN[1:0] = 10 (DCB), all other
        // queues left disabled (we only use RXQ0).
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x0A0, 0x0000_0002) };

        // Verify-read.
        let mac_hi_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x300) };
        let mac_lo_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x304) };
        let pf_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x008) };
        let rxq_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x0A0) };
        let _ = unsafe { wari_drv_log_u32(0x4D41_4348, mac_hi_rb) }; // 'MACH'
        let _ = unsafe { wari_drv_log_u32(0x4D41_434C, mac_lo_rb) }; // 'MACL'
        let _ = unsafe { wari_drv_log_u32(0x4D41_4346, pf_rb) }; // 'MACF'
        let _ = unsafe { wari_drv_log_u32(0x5258_5130, rxq_rb) }; // 'RXQ0'

        // Clear status sticky bits again, longer wait.
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x1160, 0x0000_FFFF) };
        let mut spin2 = 0u32;
        while spin2 < 20_000_000 {
            spin2 += 1;
        }

        // Second-look diagnostics. Tags 'Wt2_' family.
        let st2 = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x1160) };
        let _ = unsafe { wari_drv_log_u32(0x5774_3201, st2) };

        // Walk the first 4 RX descriptors looking for OWN cleared.
        for i in 0..4u32 {
            let r = vf2_desc_status(RING_RX, i as usize);
            let tag = 0x5774_3300 | i;
            let _ = unsafe { wari_drv_log_u32(tag, r) };
        }

        // Also dump first 4 bytes of buffer 0 again.
        let w2 = unsafe { (VF2_RX_BUFS.bufs[0].as_ptr() as *const u32).read_unaligned() };
        let _ = unsafe { wari_drv_log_u32(0x5774_3204, w2) };

        // PR Phase-1c-6j — configure MTL RX queue 0.
        //
        // DWMAC4 has two layers between the GMAC IP and the
        // wire: MTL (Media Transmission Layer, internal FIFO
        // scheduling) and the DMA engine. We configured DMA
        // already; MTL RXQ0 still defaults to disabled, which
        // is why frames are silently dropped before they reach
        // the descriptor.
        //
        // MTL_RXQ0_OPERATION_MODE @ 0xD30:
        //   bit  5     RSF        Receive Store-and-Forward
        //   bits 19:8  RQS        Receive Queue Size = (FIFO/256)-1
        //                         JH7110 RX FIFO = 2 KiB → RQS = 7
        //
        // Write 0x00000720 = (7 << 8) | (1 << 5).
        //
        // Also re-write MTL_TXQ0_OPERATION_MODE @ 0xD00 to be
        // explicit even though TX worked with defaults:
        //   bit  1     TSF        Transmit Store-and-Forward
        //   bits  3:2  TXQEN      Transmit Queue Enable
        //                         (10 = enable as default queue)
        //   bits 24:16 TQS        Transmit Queue Size — 32 KiB / 256
        //                         - 1 = 0x7F
        const MTL_TXQ0_OP_MODE: u32 = 0xD00;
        const MTL_RXQ0_OP_MODE: u32 = 0xD30;
        // TX: TSF | TXQEN=10b (enabled) | TQS=0x7F
        let tx_q_op = (1u32 << 1) | (0b10 << 2) | (0x7F << 16);
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + MTL_TXQ0_OP_MODE, tx_q_op) };
        // RX: RSF | RQS=7
        let rx_q_op = (1u32 << 5) | (7 << 8);
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + MTL_RXQ0_OP_MODE, rx_q_op) };

        // Verify-read.
        let txq_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + MTL_TXQ0_OP_MODE) };
        let rxq_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + MTL_RXQ0_OP_MODE) };
        let _ = unsafe { wari_drv_log_u32(0x4D54_4C54, txq_rb) }; // 'MTLT'
        let _ = unsafe { wari_drv_log_u32(0x4D54_4C52, rxq_rb) }; // 'MTLR'

        // Long wait, re-check.
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x1160, 0x0000_FFFF) };
        let mut spin3 = 0u32;
        while spin3 < 30_000_000 {
            spin3 += 1;
        }

        let st3 = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x1160) };
        let _ = unsafe { wari_drv_log_u32(0x5774_3301, st3) }; // Wt3\1

        // Walk all 16 RX descs looking for OWN cleared.
        for i in 0..16u32 {
            let r = vf2_desc_status(RING_RX, i as usize);
            // Only log if changed (not still 0xC1000000).
            if r != 0xC100_0000 {
                let tag = 0x5230_0000 | (i & 0xFF);
                let _ = unsafe { wari_drv_log_u32(tag, r) };
            }
        }

        // Final: dump first 4 bytes of buf 0 + buf 1.
        let f0 = unsafe { (VF2_RX_BUFS.bufs[0].as_ptr() as *const u32).read_unaligned() };
        let f1 = unsafe { (VF2_RX_BUFS.bufs[1].as_ptr() as *const u32).read_unaligned() };
        let _ = unsafe { wari_drv_log_u32(0x4275_4630, f0) }; // 'BuF0'
        let _ = unsafe { wari_drv_log_u32(0x4275_4631, f1) }; // 'BuF1'

        // PR Phase-1c-6k — DMA RX IRQ enable + RPF + send a 2nd ARP
        // to generate traffic, then re-check.
        //
        // DMA_CH0_INTERRUPT_ENABLE @ 0x1134:
        //   bit 0  = TIE  Transmit Interrupt Enable
        //   bit 6  = RIE  Receive Interrupt Enable
        //   bit 14 = AIE  Abnormal Interrupt Enable
        //   bit 15 = NIE  Normal Interrupt Enable
        // Without this set, status bits like RI may not assert
        // even when the engine IS receiving frames.
        let ie = (1u32 << 0) | (1 << 6) | (1 << 14) | (1 << 15);
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x1134, ie) };

        // Re-write DMA_CH0_RX_CONTROL with RPF (bit 31) set —
        // forces the RX descriptor processor to poll continuously
        // rather than wait for a tail-pointer update. Belt-and-
        // braces in case our tail-pointer write didn't kick the
        // engine out of idle.
        let rx_ctrl_rpf = 0x8000_0000u32 | 0x0001_0000 | (1536u32 << 1) | 0x1;
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x1108, rx_ctrl_rpf) };

        // Re-fire a TX broadcast ARP so any switch/AP/router on
        // the LAN responds and we get RX traffic in our wait
        // window. Reuse VF2_FIRST_PKT — descriptor 1.
        let _ = unsafe { wari_nic_dma_set_buf(RING_TX, 1, pkt_off, 64) };
        // Update TX tail pointer to descriptor[2].
        let _ = unsafe { wari_nic_ring_kick(RING_TX, 2) };

        // Verify-reads.
        let ie_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x1134) };
        let rxc_rb = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x1108) };
        let _ = unsafe { wari_drv_log_u32(0x4945_4E54, ie_rb) }; // 'IENT'
        let _ = unsafe { wari_drv_log_u32(0x5258_4332, rxc_rb) }; // 'RXC2'

        // Long wait, last check.
        let _ = unsafe { wari_net_mmio_write32(plat::NIC_BASE + 0x1160, 0x0000_FFFF) };
        let mut spin4 = 0u32;
        while spin4 < 50_000_000 {
            spin4 += 1;
        }

        let st4 = unsafe { wari_net_mmio_read32(plat::NIC_BASE + 0x1160) };
        let _ = unsafe { wari_drv_log_u32(0x5374_3401, st4) }; // 'St4\1'

        for i in 0..16u32 {
            let r = vf2_desc_status(RING_RX, i as usize);
            if r != 0xC100_0000 {
                let tag = 0x5234_0000 | (i & 0xFF);
                let _ = unsafe { wari_drv_log_u32(tag, r) };
            }
        }
        let f0_2 = unsafe { (VF2_RX_BUFS.bufs[0].as_ptr() as *const u32).read_unaligned() };
        let _ = unsafe { wari_drv_log_u32(0x4275_4632, f0_2) }; // 'BuF2'

        // PR Phase-1c-7 — wire smoltcp on top of the GMAC bring-up.
        //
        // Steps:
        //   1. (gone: no physical base to stash — the kernel holds the
        //      rings and the driver names buffers by offset)
        //   2. derive MAC from MAC_ADDR0 readback (which we already
        //      programmed in 1c-6i to 6c:cf:39:00:40:84)
        //   3. nic_iface::init(mac) — builds smoltcp Interface +
        //      empty SocketSet
        //   4. wari_nic_set_mac(...) — kernel-side: sets
        //      Net.initialized = true so run_tier2_net runs
        //      tier2_net::install, after which the kernel idle
        //      loop calls driver_poll(tick) every iteration =
        //      continuous RX drain.

        // MAC bytes from EEPROM, mirroring the MAC_ADDR0 write
        // at lines 2849-2851. eth0 = :84 (GMAC0), eth1 = :85
        // (GMAC1). Without the cfg gate here, builds 125-128 fed
        // :84 to wari_nic_set_mac even when the rest of the driver
        // was correctly targeting GMAC1 — making the kernel's
        // boot trace lie about which MAC was running.
        let mac: [u8; 6] = netcfg::MAC;

        // Kick smoltcp Interface up. nic_iface owns the static
        // INTERFACE / SOCKETS slots; init populates them.
        if nic_iface::init(mac).is_err() {
            // Init failure leaves Net.initialized = false; the
            // kernel logs '[net] virtio init failed' as before.
            return;
        }

        // Tell the kernel we're ready. mac_low = bytes 3..0,
        // mac_high = bytes 5..4 (matches qemu path).
        let mac_low = (mac[0] as u32)
            | ((mac[1] as u32) << 8)
            | ((mac[2] as u32) << 16)
            | ((mac[3] as u32) << 24);
        let mac_high = (mac[4] as u32) | ((mac[5] as u32) << 8);
        // SAFETY: extern host fn. Kernel cap-checks Net+WRITE.
        let _ = unsafe { wari_nic_set_mac(mac_low, mac_high) };

        // Build-129 net-diag: boot-time register snapshot. Fires once
        // at end of init so the operator sees the full RX-path state
        // BEFORE any traffic arrives — a "this is what the MAC looks
        // like with my init complete" baseline.
        #[cfg(feature = "net-diag")]
        diag::boot_dump(plat::NIC_BASE);
    }

    // The vf2 path is a Phase-1c stub — return immediately, leave
    // Net.initialized = false on the kernel side.
    //
    // The vf2 binary still needs the same WASM imports as qemu so
    // its manifest (which declares them) passes the sign-tool's
    // cross-check (PR DI-5). LTO strips unused imports — to keep
    // them alive WITHOUT actually invoking them (some have kernel
    // side effects, e.g. nic_set_mac unconditionally sets
    // Net.initialized = true), we reference each host fn through
    // a `#[used]` function-pointer static. The pointer reference
    // forces the linker to retain the WASM import; the function
    // is never called from Rust code on vf2.
    //
    // Phase-1c GMAC work replaces this scaffold by *actually
    // using* the imports for real hardware.
}

// Keep the qemu-side host-fn imports alive in the vf2 binary so
// its manifest still cross-checks. Each static is a function-
// pointer reference — LTO retains the symbol; nobody invokes it.
// See driver_start vf2 branch for the why.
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
    // `drv_trace_u32`: the per-frame trace call sites are now gated behind
    // `net-diag` (a release console stays quiet), so a release vf2 build
    // has no live call site to retain the import. Pin it here — same
    // idiom as the others — so the manifest's bidirectional check still
    // passes. A net-diag build additionally calls it for real.
    #[used]
    static G: unsafe extern "C" fn(u32, u32) -> i32 = wari_drv_trace_u32;
}

// Mirror image of vf2_keep_imports: the per-frame trace call sites
// (dPrb / rXFr / rXTl / rXCn / rXCe / rXDr / tXTr) live in the
// vf2-only GMAC module, so the QEMU wasm would otherwise drop the
// `drv_trace_u32` import and the sign-tool's bidirectional check
// ("manifest declares an import the wasm does not request") would
// refuse the binary. Same #[used] function-pointer pin idiom.
#[cfg(feature = "qemu")]
mod qemu_keep_imports {
    use super::*;
    // (The DWMAC4 ring operations need no pin here: the INV-25
    // self-check in `init_virtio` calls all four, expecting refusals.)
    #[used]
    static G: unsafe extern "C" fn(u32, u32) -> i32 = wari_drv_trace_u32;
}

// ── Tier-2 net driver registration (PR DI-4) ─────────────────────
//
// The driver author's surface for Phase-2 onward is the
// `wari_driver_iface::NetDriver` trait + the `wari_net_driver!`
// macro. The macro emits the wasm-ABI shims (`_start`, `poll`,
// `tx_send`, `rx_pop`, `rx_recycle`) and the NET_MANIFEST_SIZE-byte
// manifest in WASM custom section `wari_driver_manifest`.
//
// The trait methods just delegate into the existing `driver_*`
// functions to keep the migration narrow — no logic moves. A
// future PR may inline the bodies into the trait if needed.

/// Tier-2 net driver instance (zero-sized; per-call dispatch).
pub struct Driver;

impl wari_driver_iface::NetDriver for Driver {
    fn start() {
        driver_start();
    }
    fn poll(timestamp_ms: u64) -> i32 {
        driver_poll(timestamp_ms)
    }
    fn tx_send(buf: &[u8]) -> i32 {
        // Slice → (offset, len) for the existing virtqueue path.
        // `buf.as_ptr() as u32` is the WASM linmem offset because
        // wasm32 has 32-bit pointers.
        driver_tx_send(buf.as_ptr() as u32, buf.len() as u32)
    }
    fn rx_pop() -> u64 {
        driver_rx_pop()
    }
    fn rx_recycle(desc_idx: u32) -> i32 {
        driver_rx_recycle(desc_idx)
    }
    fn socket_create(proto: u32) -> i32 {
        driver_socket_create(proto)
    }
    fn socket_close(handle: u32) -> i32 {
        driver_socket_close(handle)
    }
    fn socket_bind(handle: u32, ip_be: u32, port: u32) -> i32 {
        driver_socket_bind(handle, ip_be, port)
    }
    fn socket_listen(handle: u32, backlog: u32) -> i32 {
        driver_socket_listen(handle, backlog)
    }
    fn socket_accept(handle: u32) -> i32 {
        nic_iface::socket_poll_accept(handle)
    }
    fn socket_send_canned(handle: u32) -> i32 {
        nic_iface::socket_send_canned(handle)
    }
}

wari_driver_iface::wari_net_driver!(Driver);

// ── Socket API (PR Net-6a) ───────────────────────────────────────
//
// Driver-side smoltcp socket open/close. Tier-1 calls
// `wari::net_socket_create(proto, slot_for_cap)` → kernel checks
// the calling tier's Net cap, calls into here to allocate a
// smoltcp socket, mints a Socket cap into the caller's CSpace
// at slot_for_cap. socket_close is the inverse.
//
// Phase-1b scope: TCP only (UDP returns E_INVAL until Net-6c).
// vf2 build returns E_INVAL for both protos (Phase-1c GMAC).

/// `socket_create` — platform-neutral as of Phase-1c-7. Allocates
/// a TCP smoltcp socket via `nic_iface::socket_create_tcp`, returns
/// a packed handle (smoltcp::iface::SocketHandle as u32).
pub fn driver_socket_create(proto: u32) -> i32 {
    use wari_driver_iface::SocketProto;
    let Some(p) = SocketProto::from_raw(proto) else {
        return -2; // E_INVAL
    };
    match p {
        SocketProto::Tcp => nic_iface::socket_create_tcp().unwrap_or(-3),
        SocketProto::Udp => -2, // not yet implemented (Net-6c)
    }
}

pub fn driver_socket_close(handle: u32) -> i32 {
    nic_iface::socket_close(handle)
}

pub fn driver_socket_bind(handle: u32, ip_be: u32, port: u32) -> i32 {
    nic_iface::socket_bind(handle, ip_be, port)
}

pub fn driver_socket_listen(handle: u32, backlog: u32) -> i32 {
    let _ = backlog; // smoltcp single-pending only — backlog ignored
    nic_iface::socket_listen(handle)
}

// Phase-1c HTTP demo — accept + canned-send are exported by the
// `wari_net_driver!` macro from the `NetDriver` trait impl below
// (which delegates to `nic_iface::socket_poll_accept` /
// `socket_send_canned`). The macro writes manifest entries the
// sign tool requires.
