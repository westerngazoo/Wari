// SPDX-License-Identifier: AGPL-3.0-only
//! Boot-time root-capability construction.
//!
//! `init_root_caps` is called once from `kmain` after the trap
//! vector is installed and before the runtime loads any signed
//! WASM module. It allocates the kernel-resident endpoints that
//! Phase-1b modules need to talk to each other and seeds each
//! known module's CSpace with the correct root caps per the static
//! `caps_for(Tier, ModuleId)` table.
//!
//! ## What lands here vs. PR 3
//!
//! - **This PR (2)**: object pools live, CSpaces are populated with
//!   real `Cap` values pointing at real `Endpoint`s with non-zero
//!   refcounts. **Nothing in the existing host-fn / runtime path
//!   reads any of this data yet.** The legacy `caps.mmio_uart`-
//!   boolean check in `runtime/host_fns.rs` continues to gate the
//!   actual MMIO write. Boot output is unchanged.
//! - **PR 3**: the mint/copy/revoke/delete syscalls land, the IPC
//!   send/recv syscalls land, and `host_fns::host_mmio_write8`'s
//!   legacy check is replaced by an IPC dispatch through the
//!   uart-driver endpoint. **At that point** the cap data this PR
//!   sets up becomes the load-bearing path.
//!
//! ## Process-id assignment (Phase 1b)
//!
//! | proc_id | role                                |
//! |---------|-------------------------------------|
//! | 0       | the kernel's own CSpace: the root cap of every boot-time object (never runs) |
//! | 1       | Tier-2 UART driver                  |
//! | 2, 3    | Tier-1 hello A and B                |
//! | 4       | Tier-2 net driver                   |
//! | 5..11   | runtime-loaded tenants (`modreg`)   |
//! | 12, 13  | IPC-flood probe client and server   |
//! | 14, 15  | socket-leak probes A and B          |
//!
//! ## Who derives from whom (ADR-006 step 2)
//!
//! Every cap a module holds is a child of a root cap the kernel keeps
//! in its own CSpace (proc 0), installed by [`grant`]. The kernel can
//! revoke any grant through the derivation tree, a provider holds no
//! power over its clients, and each object's refcount counts exactly
//! the caps naming it.
//!
//! ## Slot layout per CSpace
//!
//! Phase 1b uses simple slot numbers; PR 3's syscall surface
//! references slots by their raw `u8` index.
//!
//! - **Kernel (proc_id=0)**: the authorities — slot 0 UART endpoint,
//!   1 exit endpoint, 2 Net, 3 demo IPC endpoint, 4 NIC notification,
//!   5 EventLog, 6 IPC-flood endpoint. Every cap below is derived
//!   from one of them.
//! - **Tier-2 UART driver (proc_id=1)**:
//!   - slot 0: `Endpoint` cap to `uart_ipc_ep`, rights = `READ`
//!     (the driver receives sends on this endpoint)
//! - **Tier-2 net driver (proc_id=4)**: slot 0 `Net` READ|WRITE, slot 1
//!   NIC `Notification` READ|WRITE.
//! - **Tier-1 tenants**:
//!   - slot 0: `Endpoint` cap to `uart_ipc_ep`, rights = `WRITE`
//!     (the app sends bytes; corresponds to `caps.stdout`)
//!   - slot 1: `Endpoint` cap to `kernel_exit_ep`, rights = `WRITE`
//!     (the app sends to exit; corresponds to `caps.exit`)
//!   - baked tenants also: slot 2 `Net` READ|WRITE badged with the
//!     proc id; hello A/B slot 3 the demo IPC endpoint READ|WRITE,
//!     badged with the proc id; the IPC-flood pair slot 3 the flood
//!     endpoint READ|WRITE, badged with the proc id, and no Net cap.
//!   - guards (dynamic, `EVENTLOG` granted): slot 4 `EventLog` READ.

#![allow(dead_code)]
#![allow(clippy::doc_lazy_continuation)]

use crate::error::KernelError;

use super::cspace::{CSpace, MAX_PROCS};
use super::grants::GrantSpec;
use super::objects::Endpoint;
use super::revoke::inc_refcount;
use super::static_caps::{caps_for, ModuleId, Tier};
use super::storage::{cspaces, object_pools};
use super::types::{Cap, CapId, ObjectKind, CAP_RIGHT_READ, CAP_RIGHT_WRITE};

// ─────────────────────────────────────────────────────────────────
// Phase-1b proc-id assignments
// ─────────────────────────────────────────────────────────────────

/// Process id of the kernel's own CSpace (see [`PROC_ID_KERNEL`]).
pub const PROC_ID_RESERVED: u8 = 0;
/// Process id assigned to the signed Tier-2 UART driver.
pub const PROC_ID_TIER2_UART: u8 = 1;
/// Process id assigned to the first Tier-1 hello instance.
pub const PROC_ID_TIER1_HELLO: u8 = 2;
/// Process id assigned to the second Tier-1 hello instance — proves
/// CSpace isolation between two instances of the same WASM blob.
/// Phase 2+ replaces this hardcoded pair with a dynamic spawn API.
pub const PROC_ID_TIER1_HELLO_B: u8 = 3;
/// Process id reserved for the Phase-1b Tier-2 net driver
/// (VirtIO-net on QEMU; JH7110 GMAC on VF2 in Phase 1c). The cap is
/// installed by an extension to `init_root_caps` in PR Net-4 when the
/// signed net driver blob lands. PR Net-3 reserves the proc_id so
/// the host-fn closures can bake it in.
pub const PROC_ID_TIER2_NET: u8 = 4;
/// Process ids of the two baked socket-leak probes (`apps/sockleak`,
/// `ModuleId::Tier1SockLeak`). At the top of the table so the
/// runtime-loaded range (`modreg::PROC_ID_DYN_BASE` and up) keeps its
/// numbering; the registry's allocator skips ids already in use. A
/// runs before B (ascending id), which is what the probe relies on.
pub const PROC_ID_TIER1_SOCKLEAK_A: u8 = 14;
/// See [`PROC_ID_TIER1_SOCKLEAK_A`].
pub const PROC_ID_TIER1_SOCKLEAK_B: u8 = 15;
/// Process ids of the IPC-flood probe (`apps/ipcflood`,
/// `ModuleId::Tier1IpcFlood`, PM-115): the client calls, the server
/// receives and replies, over an Endpoint only the two of them hold.
/// Below the socket-leak probes, for the same reason as theirs.
pub const PROC_ID_TIER1_IPCFLOOD_CLIENT: u8 = 12;
/// See [`PROC_ID_TIER1_IPCFLOOD_CLIENT`].
pub const PROC_ID_TIER1_IPCFLOOD_SERVER: u8 = 13;

/// Baked Tier-1 instances that hold the default Tier-1 caps and a Net
/// cap: hello A and B, socket-leak probe A and B. Sizes the endpoint
/// and Net refcounts in `init_root_caps`.
const BAKED_TIER1_PROCS: [u8; 4] = [
    PROC_ID_TIER1_HELLO,
    PROC_ID_TIER1_HELLO_B,
    PROC_ID_TIER1_SOCKLEAK_A,
    PROC_ID_TIER1_SOCKLEAK_B,
];

/// Slot index for a module's primary cap (UART receive on Tier-2,
/// stdout on Tier-1).
/// Conventional cap-slot index for the Tier-1 Net cap (PR Net-6b).
/// Tier-1 instances that hold a Net cap can call
/// `wari::net_socket_create(proto, slot_for_cap)` — the impl
/// validates the Net cap at SLOT_NET, then mints a derived
/// Socket cap into the caller's `slot_for_cap`.
pub const SLOT_NET: u8 = 2;

/// Conventional cap-slot index for the Tier-1 demo IPC endpoint
/// (Option B brick 3b). Both hello instances hold READ+WRITE caps
/// to ONE shared endpoint here, so instance A can `ipc_call` and
/// instance B can `ipc_recv`/`ipc_reply` across their isolation
/// boundary. Phase-2 proper mints per-channel endpoints with
/// asymmetric rights (caller WRITE-only, servicer READ+WRITE); the
/// symmetric demo grant is called out in the PR's security notes.
pub const SLOT_IPC: u8 = 3;

const SLOT_PRIMARY: u8 = 0;
/// Slot index for the exit cap (Tier-1 only).
const SLOT_EXIT: u8 = 1;

/// Slot holding a guard agent's `EventLog` READ cap. Distinct from the
/// demo tenants' SLOT_NET(2)/SLOT_IPC(3): a guard holds neither. The
/// single source of truth — `runtime::wasi::event_read` checks this
/// exact slot (it re-exports this const), so the two cannot drift
/// (adversarial-review finding folded in).
pub const SLOT_EVENTLOG: u8 = 4;

// ─────────────────────────────────────────────────────────────────
// Kernel authorities (ADR-006 step 2)
// ─────────────────────────────────────────────────────────────────

/// The kernel's own CSpace. Process 0 never runs; its CSpace holds the
/// root cap of every boot-time kernel object, and every cap a module
/// holds is derived from one of them. The kernel can therefore revoke
/// any authority it handed out, and a provider (the UART or net
/// driver) holds no power over its clients' grants.
pub const PROC_ID_KERNEL: u8 = PROC_ID_RESERVED;

/// Authority slots in the kernel's CSpace.
const AUTH_UART_EP: u8 = 0;
const AUTH_EXIT_EP: u8 = 1;
const AUTH_NET: u8 = 2;
const AUTH_IPC_DEMO_EP: u8 = 3;
const AUTH_NIC_NOTIF: u8 = 4;
const AUTH_EVENTLOG: u8 = 5;
const AUTH_IPC_FLOOD_EP: u8 = 6;

const RW: u8 = CAP_RIGHT_READ | CAP_RIGHT_WRITE;

/// Install one kernel authority: a root cap over `pool_index` in the
/// kernel's CSpace, counted as one reference.
fn install_authority(
    cs: &mut [CSpace; MAX_PROCS],
    slot: u8,
    kind: ObjectKind,
    pool_index: u16,
    rights: u8,
) -> Result<(), KernelError> {
    cs[PROC_ID_KERNEL as usize].insert_root(
        slot,
        Cap {
            badge: 0,
            parent: CapId::ROOT,
            generation: 0,
            pool_index,
            kind,
            rights,
        },
    )?;
    inc_refcount(kind, pool_index);
    Ok(())
}

/// Grant `(proc_id, slot)` a cap derived from the kernel authority at
/// `authority`, with `rights` and `badge`.
///
/// # Contract
///
/// - **Postcondition on success**: the slot holds a child of the
///   authority (`Cap::derive`: rights ⊆ the authority's, same kind and
///   object, INV-10/INV-16), linked under it in the derivation tree
///   (INV-33), and the object's refcount counts it.
/// - **Errors**: `InvalidArgument` if the authority slot is empty (boot
///   cap-init has not run), the target is occupied or out of range;
///   `PermissionDenied` if `rights` exceed the authority's. Nothing is
///   changed on error.
/// - **Panics**: never.
fn grant(
    cs: &mut [CSpace; MAX_PROCS],
    proc_id: u8,
    slot: u8,
    authority: u8,
    rights: u8,
    badge: u32,
) -> Result<(), KernelError> {
    let kernel = &cs[PROC_ID_KERNEL as usize];
    let parent = kernel.get(authority);
    let id = CapId::new(PROC_ID_KERNEL, authority, kernel.generation(authority));
    let child = Cap::derive(&parent, id, rights, badge)?;
    wari_cap::revoke::insert(cs, proc_id, slot, child)?;
    inc_refcount(child.kind, child.pool_index);
    Ok(())
}

// ─────────────────────────────────────────────────────────────────
// init_root_caps
// ─────────────────────────────────────────────────────────────────

/// Allocate the boot-time kernel objects, install their root caps in
/// the kernel's CSpace, and grant each known module its caps per the
/// static `caps_for(Tier, ModuleId)` table.
///
/// # Contract
///
/// - **Precondition**: `cspaces()` and `object_pools()` static storage
///   is in its post-`const`-init state (`kmain` has not yet loaded any
///   WASM module).
/// - **Postcondition on success**:
///   - The kernel's CSpace (proc 0) holds one root cap per object: the
///     UART and exit endpoints, the Net object, the demo IPC endpoint,
///     the NIC notification, the EventLog facility and the IPC-flood
///     endpoint.
///   - Every module cap is a child of one of those roots: UART driver
///     READ on the UART endpoint; each baked Tier-1 WRITE on stdout and
///     exit, READ|WRITE on the demo endpoint and READ|WRITE on Net,
///     badged with its proc id; the net driver READ|WRITE on Net and on
///     the NIC notification; the IPC-flood pair WRITE on stdout and
///     exit and READ|WRITE on the flood endpoint, badged with its proc
///     id.
///   - Every object's refcount equals the number of caps naming it.
/// - **Errors**: `OutOfHandles` if a pool overflows; `InvalidArgument`
///   if a slot is already occupied. Either way boot stops.
///
/// # Why this is in `cap::boot` (not in main `boot.rs`)
///
/// `kernel/src/boot.rs` hosts the staged boot sequence (UART, banner,
/// MMU, traps, …) — those stages know nothing about capabilities.
pub fn init_root_caps() -> Result<(), KernelError> {
    let pools = object_pools();
    let uart_ipc_ep = pools.endpoints.alloc(Endpoint::new())?;
    let kernel_exit_ep = pools.endpoints.alloc(Endpoint::new())?;
    let demo_ep = pools.endpoints.alloc(Endpoint::new())?;
    let flood_ep = pools.endpoints.alloc(Endpoint::new())?;
    // Phase 1b QEMU = VirtIO (nic_kind 0); VF2 = GMAC (1). R2S
    // first-light never reaches init_root_caps (kmain halts before
    // it), but this must compile; 0 is a placeholder never observed.
    #[cfg(feature = "qemu")]
    let nic_kind = 0u8;
    #[cfg(feature = "vf2")]
    let nic_kind = 1u8;
    #[cfg(feature = "r2s")]
    let nic_kind = 0u8;
    let net = pools.nets.alloc(super::objects::Net::new(nic_kind))?;
    let nic_notif = pools
        .notifications
        .alloc(super::objects::Notification::new())?;
    let _ = pools; // drop the borrow before taking cspaces (storage.rs)

    let cs = cspaces();
    install_authority(cs, AUTH_UART_EP, ObjectKind::Endpoint, uart_ipc_ep, RW)?;
    install_authority(cs, AUTH_EXIT_EP, ObjectKind::Endpoint, kernel_exit_ep, RW)?;
    install_authority(cs, AUTH_NET, ObjectKind::Net, net, RW)?;
    install_authority(cs, AUTH_IPC_DEMO_EP, ObjectKind::Endpoint, demo_ep, RW)?;
    install_authority(cs, AUTH_NIC_NOTIF, ObjectKind::Notification, nic_notif, RW)?;
    // EventLog is a singleton facility (one kernel ring): the cap names
    // authority, not a pool object, so pool_index is unused.
    install_authority(cs, AUTH_EVENTLOG, ObjectKind::EventLog, 0, CAP_RIGHT_READ)?;
    install_authority(cs, AUTH_IPC_FLOOD_EP, ObjectKind::Endpoint, flood_ep, RW)?;

    // Tier-2 UART driver: receives on the UART endpoint.
    if caps_for(Tier::Two, ModuleId::Tier2Uart).mmio_uart {
        grant(
            cs,
            PROC_ID_TIER2_UART,
            SLOT_PRIMARY,
            AUTH_UART_EP,
            CAP_RIGHT_READ,
            0,
        )?;
    }

    // Tier-2 net driver: drives the NIC (slot 0) and waits on its IRQ
    // notification (slot 1, `wari::notification_wait(1)`). Without the
    // Net cap its first MMIO call is refused with E_PERM — the safe
    // failure mode.
    grant(cs, PROC_ID_TIER2_NET, SLOT_PRIMARY, AUTH_NET, RW, 0)?;
    grant(cs, PROC_ID_TIER2_NET, 1, AUTH_NIC_NOTIF, RW, 0)?;

    // Baked Tier-1 tenants: stdout + exit, a Net cap badged with the
    // tenant's proc id (per-tenant identity for socket accounting),
    // and, for hello A/B only, the demo IPC endpoint they call each
    // other through. The IPC cap is badged with the tenant's proc id
    // too: the receiver of a message learns who sent it from that
    // badge (INV-15).
    let tier1_caps = caps_for(Tier::One, ModuleId::Tier1Hello);
    for pid in BAKED_TIER1_PROCS {
        install_tier1_caps(cs, pid, &tier1_caps)?;
        grant(cs, pid, SLOT_NET, AUTH_NET, RW, pid as u32)?;
    }
    for pid in [PROC_ID_TIER1_HELLO, PROC_ID_TIER1_HELLO_B] {
        grant(cs, pid, SLOT_IPC, AUTH_IPC_DEMO_EP, RW, pid as u32)?;
    }
    // IPC-flood pair (PM-115): stdout + exit and their own Endpoint.
    // No Net cap: the probe only blocks on IPC.
    for pid in [PROC_ID_TIER1_IPCFLOOD_CLIENT, PROC_ID_TIER1_IPCFLOOD_SERVER] {
        install_tier1_caps(cs, pid, &caps_for(Tier::One, ModuleId::Tier1IpcFlood))?;
        grant(cs, pid, SLOT_IPC, AUTH_IPC_FLOOD_EP, RW, pid as u32)?;
    }

    // Bind the NIC IRQ. QEMU virt routes VirtIO MMIO devices to PLIC
    // IRQs starting at 1; the 4th device (VirtIO-net at 0x10008000) is
    // IRQ 8. The VF2 GMAC driver polls, so nothing is bound there.
    #[cfg(feature = "qemu")]
    {
        let nic_irq: u32 = 8;
        crate::mmio::plic::bind_irq_to_notification(nic_irq, nic_notif)?;
        crate::mmio::plic::enable_irq(nic_irq, 1)?;
    }

    Ok(())
}

/// Install a runtime-loaded module's cap set: the unconditional
/// baseline (stdout + exit) plus exactly the optional authorities in
/// `granted` — the **already-attenuated** result of the Supervisor's
/// `requested & ceiling`. This function installs; it does not decide.
/// The deciding — attenuation — happens in `modreg::spawn_with_grants`
/// against `wari_cap::grants` and is host-tested there and in the
/// pure crate; here we only wire the granted bits to CSpace slots.
///
/// # Contract
///
/// - Precondition: `init_root_caps` has completed (the kernel
///   authorities exist); `proc_id < MAX_PROCS`.
/// - Postcondition: the CSpace at `proc_id` is cleared, then holds
///   stdout + exit, plus an `EventLog` READ cap iff `granted` contains
///   `EVENTLOG` — each a counted child of a kernel authority. No
///   authority outside `granted` is present.
/// - Errors: `InvalidArgument` if `proc_id` is out of range or is the
///   kernel's own (0), boot cap-init has not run, or the CSpace is
///   still linked to another one (`reset_isolated`, INV-33). A grant
///   failing midway leaves the CSpace holding the grants made so far,
///   linked to proc 0, so that proc id cannot be reset until a
///   revoke-based teardown exists; no path reaches that today (every
///   grant's preconditions hold once `init_root_caps` has run).
/// - Panics: never.
pub fn install_tier1_grants(proc_id: u8, granted: GrantSpec) -> Result<(), KernelError> {
    if (proc_id as usize) >= MAX_PROCS || proc_id == PROC_ID_KERNEL {
        return Err(KernelError::InvalidArgument);
    }
    let cs = cspaces();
    // Clear the whole CSpace FIRST, then install only the granted caps,
    // so a reused proc_id never inherits the prior tenant's caps in the
    // untouched slots. The reset goes through `wari-cap`, which refuses
    // it while a cap here is still linked to another CSpace — every
    // tenant cap is a child of a kernel authority, so a reused proc id
    // needs a revoke-based teardown first (INV-33).
    wari_cap::revoke::reset_isolated(cs, proc_id)?;
    let tier1_caps = caps_for(Tier::One, ModuleId::Dynamic(0));
    install_tier1_caps(cs, proc_id, &tier1_caps)?;
    if granted.contains(GrantSpec::EVENTLOG) {
        grant(cs, proc_id, SLOT_EVENTLOG, AUTH_EVENTLOG, CAP_RIGHT_READ, 0)?;
    }
    // GrantSpec::NET is never in any current ceiling, so it is never
    // present in `granted`. When the networked-module attestation brick
    // lands, it grants `AUTH_NET` here, badged with `proc_id`, exactly
    // as `init_root_caps` does for the baked tenants.
    Ok(())
}

/// Grant a Tier-1 its stdout + exit caps, per the flags in `tier1_caps`.
fn install_tier1_caps(
    cs: &mut [CSpace; MAX_PROCS],
    proc_id: u8,
    tier1_caps: &super::Caps,
) -> Result<(), KernelError> {
    if tier1_caps.stdout {
        grant(cs, proc_id, SLOT_PRIMARY, AUTH_UART_EP, CAP_RIGHT_WRITE, 0)?;
    }
    if tier1_caps.exit {
        grant(cs, proc_id, SLOT_EXIT, AUTH_EXIT_EP, CAP_RIGHT_WRITE, 0)?;
    }
    Ok(())
}
