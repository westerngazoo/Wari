// SPDX-License-Identifier: AGPL-3.0-only
//! Capability revocation cascade.
//!
//! Revoking a cap invalidates that cap **and every descendant** of it
//! in the derivation tree. A descendant is any cap whose `parent`
//! chain (followed transitively) reaches the revoked cap.
//!
//! Extracted from `kernel/src/cap/revoke.rs` (B-3 slice 3,
//! `docs/kernel-host-testing-design.md`) and **parameterized**: every
//! function here takes the CSpace array and object pools as `&mut`
//! arguments instead of reaching for the kernel's statics. The kernel
//! binding (`kernel/src/cap/revoke.rs`) passes
//! `storage::{cspaces(), object_pools()}` and keeps the original
//! signatures, so syscall call sites are unchanged — and the cascade
//! is host-testable against synthetic CSpaces for the first time.
//!
//! ## Algorithm
//!
//! **Phase A — discovery (no mutation)**:
//!
//! 1. Initialize the revoke set R = {(target_proc, target_slot)}.
//! 2. Repeat until no changes:
//!    For every (proc, slot) in every CSpace, if cap is not empty
//!    and `cap.parent` is non-ROOT and `(cap.parent.proc, .slot)` is
//!    in R and `cap.parent.generation` matches the parent slot's
//!    current generation (else cap is orphaned, INV-17 anti-ABA),
//!    add (proc, slot) to R.
//!
//! **Phase B — clear (mutation)**:
//!
//! For every (proc, slot) in R: read `(kind, pool_index)`, clear the
//! cap, bump the slot generation, then decrement that object's
//! refcount — deallocating it when the count reaches zero.
//!
//! ## Deleting one cap without breaking the tree (PM-88)
//!
//! The tree is a parent-pointer tree: a cap names its parent by
//! `(proc, slot, generation)` and nothing names the children. Deleting
//! a cap bumps its slot's generation (INV-17), so a child that still
//! named it would match no live cap and no revoke walk would reach it
//! again — two calls (`cap_mint`, then `cap_delete` of the parent)
//! would put a cap out of its ancestors' reach. [`delete`] therefore
//! re-parents the deleted cap's children onto the deleted cap's own
//! parent first. This is the guarantee seL4's mapping database gives
//! (`cteDelete` unlinks a node from the depth-ordered MDB list, so its
//! children stay below the grandparent and `Revoke` on any ancestor
//! still reaches them), kept on Wari's parent-pointer layout.
//!
//! ## Complexity
//!
//! Discovery: worst case `MAX_PROCS × CSPACE_SLOTS = 4 096` passes,
//! each scanning the same 4 096 caps → ~16 M cap inspections.
//! Microseconds on a modern RV64 core; revoke is not a hot path.
//!
//! ## Atomicity
//!
//! Phase 1b runs revoke to completion under INV-1 (single-hart
//! kernel, interrupts masked during S-mode trap service). No other
//! code path observes a partial revoke.

#![allow(clippy::doc_lazy_continuation)]

use wari_error::KernelError;

use crate::cspace::{CSpace, CSPACE_SLOTS, MAX_PROCS};
use crate::objects::ObjectPools;
use crate::types::{Cap, CapId, ObjectKind};

// ─────────────────────────────────────────────────────────────────
// RevokeSet — fixed-size bitmap of (proc_id, slot) pairs
// ─────────────────────────────────────────────────────────────────

/// Number of `u64` words in the revoke bitmap.
///
/// `MAX_PROCS × CSPACE_SLOTS = 16 × 256 = 4 096` bits = 64 u64 words
/// = 512 bytes.
const REVOKE_BITS_WORDS: usize = (MAX_PROCS * CSPACE_SLOTS).div_ceil(64);

/// Stack-allocated bitmap tracking which CSpace slots are part of
/// the current revoke cascade.
struct RevokeSet {
    bits: [u64; REVOKE_BITS_WORDS],
}

impl RevokeSet {
    const fn new() -> Self {
        Self {
            bits: [0; REVOKE_BITS_WORDS],
        }
    }

    /// Bit index for `(proc_id, slot)`.
    const fn idx(proc_id: u8, slot: u8) -> usize {
        proc_id as usize * CSPACE_SLOTS + slot as usize
    }

    fn add(&mut self, proc_id: u8, slot: u8) {
        let i = Self::idx(proc_id, slot);
        self.bits[i / 64] |= 1u64 << (i % 64);
    }

    fn contains(&self, proc_id: u8, slot: u8) -> bool {
        let i = Self::idx(proc_id, slot);
        (self.bits[i / 64] >> (i % 64)) & 1 == 1
    }
}

// ─────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────

/// Revoke the cap at `(proc_id, slot)` and every descendant.
///
/// # Contract
///
/// - **Precondition**: callers bounds-check `proc_id < MAX_PROCS`
///   and `slot < CSPACE_SLOTS` (INV-18). This function repeats the
///   check defensively.
/// - **Postcondition on success**:
///   - The cap at `(proc_id, slot)` and every descendant are empty.
///   - Every cleared slot's generation counter has been bumped.
///   - Every kernel object whose refcount dropped to zero has been
///     returned to its pool — except Sockets, which are left capless
///     for [`take_capless_socket`] (INV-26).
/// - **Errors**: `KernelError::InvalidArgument` if the initial slot
///   is empty or out of range.
/// - **Panics**: never.
pub fn revoke(
    cs: &mut [CSpace; MAX_PROCS],
    pools: &mut ObjectPools,
    proc_id: u8,
    slot: u8,
) -> Result<(), KernelError> {
    if (proc_id as usize) >= MAX_PROCS || (slot as usize) >= CSPACE_SLOTS {
        return Err(KernelError::InvalidArgument);
    }
    if cs[proc_id as usize].slots[slot as usize].is_empty() {
        return Err(KernelError::InvalidArgument);
    }

    let mut set = RevokeSet::new();
    set.add(proc_id, slot);
    discover(cs, &mut set);
    clear(cs, pools, &set);

    Ok(())
}

/// Delete the single cap at `(proc_id, slot)` — no cascade — and hand
/// its children to its parent, so a revoke of any ancestor still
/// reaches them (PM-88; see the module docs).
///
/// # Contract
///
/// - **Precondition**: none beyond the types; bounds are checked here
///   (INV-18).
/// - **Postcondition on success**:
///   - Every cap whose parent was this cap (at this slot's current
///     generation) now names this cap's parent instead — `CapId::ROOT`
///     if this cap was a root, in which case the children become roots.
///   - The slot is empty and its generation bumped (INV-17).
///   - The object's refcount is decremented, freeing it at zero
///     (Sockets excepted, INV-26 — see [`dec_refcount`]).
///   - Returns the deleted cap's kind, so the caller can run the
///     INV-26 socket drain when it was a Socket.
/// - **Errors**: `KernelError::InvalidArgument` if the slot is out of
///   range or empty; nothing is changed.
/// - **Panics**: never.
///
/// Cost: one pass over every slot of every CSpace (4 096 caps).
///
/// # Example
///
/// ```
/// use wari_cap::cspace::{CSpace, MAX_PROCS};
/// use wari_cap::objects::ObjectPools;
/// use wari_cap::revoke::delete;
/// let mut cs = [const { CSpace::new() }; MAX_PROCS];
/// let mut pools = ObjectPools::new();
/// // Deleting an empty slot is refused and changes nothing.
/// assert!(delete(&mut cs, &mut pools, 0, 1).is_err());
/// ```
pub fn delete(
    cs: &mut [CSpace; MAX_PROCS],
    pools: &mut ObjectPools,
    proc_id: u8,
    slot: u8,
) -> Result<ObjectKind, KernelError> {
    // `slot: u8` always indexes a 256-slot CSpace (INV-18); only the
    // process index needs a check.
    if (proc_id as usize) >= MAX_PROCS {
        return Err(KernelError::InvalidArgument);
    }
    let victim = cs[proc_id as usize].slots[slot as usize];
    if victim.is_empty() {
        return Err(KernelError::InvalidArgument);
    }
    let me = CapId::new(
        proc_id,
        slot,
        cs[proc_id as usize].generations[slot as usize],
    );
    for space in cs.iter_mut() {
        for cap in space.slots.iter_mut() {
            if !cap.is_empty() && cap.parent == me {
                cap.parent = victim.parent;
            }
        }
    }
    let space = &mut cs[proc_id as usize];
    space.slots[slot as usize] = Cap::empty();
    space.generations[slot as usize] = space.generations[slot as usize].saturating_add(1);
    dec_refcount(pools, victim.kind, victim.pool_index);
    Ok(victim.kind)
}

/// Decrement a kernel object's refcount, deallocating if zero. Used
/// by `cap_delete` (single-cap removal, no cascade) and by the
/// cascade-clear path in this module.
///
/// # Contract
/// - Out-of-range or unallocated `pool_index` is a no-op (the object
///   is already gone; double-decrement cannot underflow past the
///   `saturating_sub`).
/// - **Socket is the exception to "deallocating if zero"**: a Socket
///   whose refcount reaches zero stays allocated, *capless*. It
///   stands for a driver-side socket this pure crate cannot close;
///   the kernel drains capless entries with [`take_capless_socket`],
///   closing each in the driver. Freeing the entry here instead would
///   lose the only record of the driver handle (INV-26).
/// - Panics: never.
pub fn dec_refcount(pools: &mut ObjectPools, kind: ObjectKind, pool_index: u16) {
    match kind {
        ObjectKind::Empty => {}
        // Singleton facility, no pool object — nothing to refcount.
        ObjectKind::EventLog => {}
        ObjectKind::Endpoint => {
            if let Some(obj) = pools.endpoints.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_sub(1);
                if obj.refcount == 0 {
                    let _ = pools.endpoints.dealloc(pool_index);
                }
            }
        }
        ObjectKind::Notification => {
            if let Some(obj) = pools.notifications.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_sub(1);
                if obj.refcount == 0 {
                    let _ = pools.notifications.dealloc(pool_index);
                }
            }
        }
        ObjectKind::Untyped => {
            if let Some(obj) = pools.untypeds.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_sub(1);
                if obj.refcount == 0 {
                    let _ = pools.untypeds.dealloc(pool_index);
                }
            }
        }
        ObjectKind::Frame => {
            if let Some(obj) = pools.frames.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_sub(1);
                if obj.refcount == 0 {
                    let _ = pools.frames.dealloc(pool_index);
                }
            }
        }
        ObjectKind::Net => {
            if let Some(obj) = pools.nets.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_sub(1);
                if obj.refcount == 0 {
                    let _ = pools.nets.dealloc(pool_index);
                }
            }
        }
        ObjectKind::Socket => {
            // No dealloc at zero: see the contract above (INV-26).
            if let Some(obj) = pools.sockets.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_sub(1);
            }
        }
    }
}

/// Remove one capless Socket from the pool and return the driver
/// handle it recorded, or `None` when every allocated Socket still
/// has a cap.
///
/// A Socket is capless when it is allocated with refcount zero: the
/// last cap naming it was deleted, revoked or closed
/// ([`dec_refcount`]). The caller owns the returned handle and must
/// close it in the driver; calling this in a loop until `None` drains
/// every capless entry (INV-26).
///
/// # Contract
/// - Precondition: no Socket is between `alloc` and its first
///   `inc_refcount` — the kernel's `net_socket_create` does both
///   without an intervening drain (INV-1, single hart).
/// - Postcondition on `Some(h)`: the entry that recorded `h` is
///   deallocated; no cap can name it (its refcount was zero).
/// - Panics: never.
pub fn take_capless_socket(pools: &mut ObjectPools) -> Option<u32> {
    for index in 0..crate::objects::SOCKET_POOL_CAPACITY as u16 {
        let capless = matches!(pools.sockets.get(index), Some(s) if s.refcount == 0);
        if capless {
            return pools.sockets.dealloc(index).ok().map(|s| s.smoltcp_handle);
        }
    }
    None
}

/// Increment a kernel object's refcount. Used by mint / copy when a
/// new cap is installed pointing at an existing object.
///
/// # Contract
/// - Out-of-range or unallocated `pool_index` is a no-op.
/// - Saturates at `u16::MAX` (no wraparound).
/// - Panics: never.
pub fn inc_refcount(pools: &mut ObjectPools, kind: ObjectKind, pool_index: u16) {
    match kind {
        ObjectKind::Empty => {}
        // Singleton facility, no pool object — nothing to refcount.
        ObjectKind::EventLog => {}
        ObjectKind::Endpoint => {
            if let Some(obj) = pools.endpoints.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_add(1);
            }
        }
        ObjectKind::Notification => {
            if let Some(obj) = pools.notifications.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_add(1);
            }
        }
        ObjectKind::Untyped => {
            if let Some(obj) = pools.untypeds.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_add(1);
            }
        }
        ObjectKind::Frame => {
            if let Some(obj) = pools.frames.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_add(1);
            }
        }
        ObjectKind::Net => {
            if let Some(obj) = pools.nets.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_add(1);
            }
        }
        ObjectKind::Socket => {
            if let Some(obj) = pools.sockets.get_mut(pool_index) {
                obj.refcount = obj.refcount.saturating_add(1);
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────
// Phase A: discovery
// ─────────────────────────────────────────────────────────────────

// NOTE on loop bounds: proc/slot indices iterate as `usize` and are
// cast to `u8` per-element. `CSPACE_SLOTS` is 256 — exactly the u8
// value space — so `0..CSPACE_SLOTS as u8` would truncate 256 to 0
// and never iterate. That exact bug shipped in the pre-extraction
// kernel version of this file and made the whole cascade a no-op;
// the regression tests below pin the corrected behavior.

fn discover(cs: &[CSpace; MAX_PROCS], set: &mut RevokeSet) {
    let mut changed = true;
    while changed {
        changed = false;
        for proc_idx in 0..MAX_PROCS {
            for slot_idx in 0..CSPACE_SLOTS {
                let (p, s) = (proc_idx as u8, slot_idx as u8);
                if set.contains(p, s) {
                    continue;
                }
                let cap = &cs[proc_idx].slots[slot_idx];
                if cap.is_empty() {
                    continue;
                }
                if cap.parent.is_root() {
                    continue;
                }
                let p_proc = cap.parent.proc_id();
                let p_slot = cap.parent.slot();
                let p_gen = cap.parent.generation();
                if !set.contains(p_proc, p_slot) {
                    continue;
                }
                // INV-17 anti-ABA: the parent slot's current
                // generation must match the generation recorded in
                // this cap's parent reference. Otherwise the reference
                // names an earlier occupant of that slot and the cap
                // is NOT a descendant of the current target. Since
                // PM-88 `delete` re-parents before it bumps, so this
                // is defence in depth: a well-formed tree holds no
                // such stale reference.
                if cs[p_proc as usize].generations[p_slot as usize] != p_gen {
                    continue;
                }
                set.add(p, s);
                changed = true;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────
// Phase B: clear
// ─────────────────────────────────────────────────────────────────

fn clear(cs: &mut [CSpace; MAX_PROCS], pools: &mut ObjectPools, set: &RevokeSet) {
    for (proc_idx, cspace) in cs.iter_mut().enumerate() {
        for slot_idx in 0..CSPACE_SLOTS {
            if !set.contains(proc_idx as u8, slot_idx as u8) {
                continue;
            }
            let slot = &mut cspace.slots[slot_idx];
            if slot.is_empty() {
                continue;
            }
            let (kind, pool_index) = (slot.kind, slot.pool_index);
            *slot = Cap::empty();
            let g = &mut cspace.generations[slot_idx];
            *g = g.saturating_add(1);
            dec_refcount(pools, kind, pool_index);
        }
    }
}

// ─────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::{Endpoint, Socket};
    use crate::types::{CapId, CAP_RIGHT_GRANT, CAP_RIGHT_READ, CAP_RIGHT_WRITE};

    // ---- helpers ----

    fn fresh() -> ([CSpace; MAX_PROCS], ObjectPools) {
        ([const { CSpace::new() }; MAX_PROCS], ObjectPools::new())
    }

    /// Install a root (kernel-minted, parent = ROOT) Endpoint cap at
    /// `(proc_id, slot)` over a freshly-allocated endpoint. Returns
    /// the endpoint's pool index.
    fn install_root_ep(
        cs: &mut [CSpace; MAX_PROCS],
        pools: &mut ObjectPools,
        proc_id: u8,
        slot: u8,
    ) -> u16 {
        let ep_idx = pools.endpoints.alloc(Endpoint::new()).unwrap();
        inc_refcount(pools, ObjectKind::Endpoint, ep_idx);
        cs[proc_id as usize].slots[slot as usize] = Cap {
            badge: 0,
            parent: CapId::ROOT,
            generation: cs[proc_id as usize].generations[slot as usize] as u32,
            pool_index: ep_idx,
            kind: ObjectKind::Endpoint,
            rights: CAP_RIGHT_READ | CAP_RIGHT_WRITE | CAP_RIGHT_GRANT,
        };
        ep_idx
    }

    /// Derive a child of the cap at `parent` and install it at
    /// `child`, recording the parent slot's CURRENT generation (the
    /// well-formed, non-orphaned case).
    fn install_child(
        cs: &mut [CSpace; MAX_PROCS],
        pools: &mut ObjectPools,
        parent: (u8, u8),
        child: (u8, u8),
    ) {
        let (pp, ps) = parent;
        let p_gen = cs[pp as usize].generations[ps as usize];
        let parent_cap = cs[pp as usize].slots[ps as usize];
        let parent_id = CapId::new(pp, ps, p_gen);
        let child_cap = Cap::derive(&parent_cap, parent_id, CAP_RIGHT_READ, 0).unwrap();
        inc_refcount(pools, child_cap.kind, child_cap.pool_index);
        cs[child.0 as usize].slots[child.1 as usize] = child_cap;
    }

    // ---- RevokeSet (moved from the kernel; the starts-empty scan
    // now actually iterates all 4 096 bits — see the loop-bounds
    // NOTE above) ----

    #[test]
    fn revoke_set_starts_empty() {
        let s = RevokeSet::new();
        for p in 0..MAX_PROCS {
            for s_idx in 0..CSPACE_SLOTS {
                assert!(!s.contains(p as u8, s_idx as u8));
            }
        }
    }

    #[test]
    fn revoke_set_add_and_contains() {
        let mut s = RevokeSet::new();
        s.add(2, 5);
        assert!(s.contains(2, 5));
        assert!(!s.contains(2, 6));
        assert!(!s.contains(3, 5));
    }

    #[test]
    fn revoke_set_handles_extremes() {
        let mut s = RevokeSet::new();
        s.add(0, 0);
        s.add((MAX_PROCS - 1) as u8, (CSPACE_SLOTS - 1) as u8);
        assert!(s.contains(0, 0));
        assert!(s.contains((MAX_PROCS - 1) as u8, (CSPACE_SLOTS - 1) as u8));
    }

    #[test]
    fn revoke_set_bit_isolation() {
        let mut s = RevokeSet::new();
        s.add(7, 100);
        // Adjacent bits in same word stay clear.
        assert!(!s.contains(7, 99));
        assert!(!s.contains(7, 101));
        // Different proc, same slot stays clear.
        assert!(!s.contains(8, 100));
    }

    // ---- the cascade itself (new — first host coverage ever) ----

    #[test]
    fn revoke_clears_target_and_frees_object() {
        let (mut cs, mut pools) = fresh();
        let ep_idx = install_root_ep(&mut cs, &mut pools, 0, 1);

        revoke(&mut cs, &mut pools, 0, 1).unwrap();

        assert!(cs[0].slots[1].is_empty());
        // Generation bumped so stale children are orphaned (INV-17).
        assert_eq!(cs[0].generations[1], 1);
        // Refcount hit zero → endpoint returned to the pool.
        assert!(!pools.endpoints.is_allocated(ep_idx));
    }

    #[test]
    fn revoke_cascades_to_descendants() {
        let (mut cs, mut pools) = fresh();
        let ep_idx = install_root_ep(&mut cs, &mut pools, 0, 1);
        install_child(&mut cs, &mut pools, (0, 1), (1, 3));
        install_child(&mut cs, &mut pools, (1, 3), (2, 5)); // grandchild
        assert_eq!(pools.endpoints.get(ep_idx).unwrap().refcount, 3);

        revoke(&mut cs, &mut pools, 0, 1).unwrap();

        assert!(cs[0].slots[1].is_empty());
        assert!(cs[1].slots[3].is_empty());
        assert!(cs[2].slots[5].is_empty());
        assert!(!pools.endpoints.is_allocated(ep_idx));
    }

    #[test]
    fn cascade_reaches_the_last_slot() {
        // Regression pin for the `256 as u8 == 0` loop-bounds bug the
        // pre-extraction kernel shipped: with an empty iteration
        // range, neither the target nor any descendant was ever
        // cleared. Slot 255 is the last slot the scan visits.
        let (mut cs, mut pools) = fresh();
        let ep_idx = install_root_ep(&mut cs, &mut pools, 0, 255);
        install_child(&mut cs, &mut pools, (0, 255), (15, 255));

        revoke(&mut cs, &mut pools, 0, 255).unwrap();

        assert!(cs[0].slots[255].is_empty());
        assert!(cs[15].slots[255].is_empty());
        assert!(!pools.endpoints.is_allocated(ep_idx));
    }

    #[test]
    fn sibling_cap_to_same_object_survives() {
        // A second ROOT cap to the same endpoint is not a descendant
        // of the revoked one — it must survive, and the object must
        // stay allocated with its refcount decremented by exactly the
        // caps that died.
        let (mut cs, mut pools) = fresh();
        let ep_idx = install_root_ep(&mut cs, &mut pools, 0, 1);
        // Second root cap in another proc, same endpoint.
        cs[1].slots[1] = Cap {
            badge: 0,
            parent: CapId::ROOT,
            generation: 0,
            pool_index: ep_idx,
            kind: ObjectKind::Endpoint,
            rights: CAP_RIGHT_READ,
        };
        inc_refcount(&mut pools, ObjectKind::Endpoint, ep_idx);

        revoke(&mut cs, &mut pools, 0, 1).unwrap();

        assert!(cs[0].slots[1].is_empty());
        assert!(!cs[1].slots[1].is_empty());
        assert!(pools.endpoints.is_allocated(ep_idx));
        assert_eq!(pools.endpoints.get(ep_idx).unwrap().refcount, 1);
    }

    #[test]
    fn orphaned_child_survives_cascade() {
        // INV-17 anti-ABA: a child whose recorded parent generation
        // no longer matches the parent slot's current generation is
        // orphaned — NOT a descendant of the current occupant — and
        // must not be swept.
        let (mut cs, mut pools) = fresh();
        let ep_idx = install_root_ep(&mut cs, &mut pools, 0, 1);
        install_child(&mut cs, &mut pools, (0, 1), (1, 3));
        // Simulate the parent slot having been freed and re-occupied
        // since the child was minted: bump the slot generation past
        // the one the child recorded.
        cs[0].generations[1] = cs[0].generations[1].saturating_add(1);

        revoke(&mut cs, &mut pools, 0, 1).unwrap();

        // Target cleared; orphan untouched; object survives because
        // the orphan still holds a reference.
        assert!(cs[0].slots[1].is_empty());
        assert!(!cs[1].slots[3].is_empty());
        assert!(pools.endpoints.is_allocated(ep_idx));
        assert_eq!(pools.endpoints.get(ep_idx).unwrap().refcount, 1);
    }

    /// PM-88: delete a cap in the middle of a chain, then revoke the
    /// root. The grandchild must go with it. Before the fix it survived
    /// as an orphan (its parent reference named the bumped slot).
    #[test]
    fn pm88_revoke_reaches_the_child_of_a_deleted_cap() {
        let (mut cs, mut pools) = fresh();
        let ep_idx = install_root_ep(&mut cs, &mut pools, 0, 1); // Net-like root
        install_child(&mut cs, &mut pools, (0, 1), (0, 2)); // Socket-like child
        install_child(&mut cs, &mut pools, (0, 2), (0, 3)); // grandchild H

        assert_eq!(delete(&mut cs, &mut pools, 0, 2), Ok(ObjectKind::Endpoint));

        revoke(&mut cs, &mut pools, 0, 1).unwrap();

        assert!(cs[0].slots[1].is_empty(), "root revoked");
        assert!(
            cs[0].slots[3].is_empty(),
            "the grandchild survived the revoke of its ancestor (PM-88)"
        );
        assert!(
            !pools.endpoints.is_allocated(ep_idx),
            "object still referenced"
        );
    }

    #[test]
    fn delete_hands_children_to_the_grandparent() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 0, 1);
        install_child(&mut cs, &mut pools, (0, 1), (0, 2));
        install_child(&mut cs, &mut pools, (0, 2), (0, 3));
        install_child(&mut cs, &mut pools, (0, 2), (2, 7)); // in another CSpace
        let root_id = CapId::new(0, 1, cs[0].generations[1]);

        delete(&mut cs, &mut pools, 0, 2).unwrap();

        assert!(cs[0].slots[2].is_empty());
        assert_eq!(cs[0].slots[3].parent, root_id);
        assert_eq!(cs[2].slots[7].parent, root_id);
    }

    /// Several levels: deleting two middle caps in turn still leaves the
    /// leaf under the root, and the root's revoke clears everything.
    #[test]
    fn delete_keeps_a_deep_chain_reachable() {
        let (mut cs, mut pools) = fresh();
        let ep_idx = install_root_ep(&mut cs, &mut pools, 0, 1);
        install_child(&mut cs, &mut pools, (0, 1), (0, 2));
        install_child(&mut cs, &mut pools, (0, 2), (0, 3));
        install_child(&mut cs, &mut pools, (0, 3), (0, 4));

        delete(&mut cs, &mut pools, 0, 3).unwrap();
        delete(&mut cs, &mut pools, 0, 2).unwrap();
        revoke(&mut cs, &mut pools, 0, 1).unwrap();

        assert!((1..=4).all(|s| cs[0].slots[s].is_empty()));
        assert!(!pools.endpoints.is_allocated(ep_idx));
    }

    /// Deleting a root makes its children roots: nothing above them is
    /// left to revoke, and they keep the object alive.
    #[test]
    fn deleting_a_root_makes_its_children_roots() {
        let (mut cs, mut pools) = fresh();
        let ep_idx = install_root_ep(&mut cs, &mut pools, 0, 1);
        install_child(&mut cs, &mut pools, (0, 1), (0, 2));

        delete(&mut cs, &mut pools, 0, 1).unwrap();

        assert_eq!(cs[0].slots[2].parent, CapId::ROOT);
        assert!(pools.endpoints.is_allocated(ep_idx));
        assert_eq!(pools.endpoints.get(ep_idx).unwrap().refcount, 1);
    }

    /// After a delete, a new cap minted into the same slot must not
    /// adopt anything: the old occupant's children were handed up, so
    /// the new occupant's revoke takes its own child and nothing else.
    /// (The stale-reference case that only the generation comparison
    /// can reject is `orphaned_child_survives_cascade`.)
    #[test]
    fn a_reused_slot_does_not_inherit_the_old_children() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 0, 1);
        install_child(&mut cs, &mut pools, (0, 1), (0, 2));
        install_child(&mut cs, &mut pools, (0, 2), (0, 3)); // old occupant's child

        delete(&mut cs, &mut pools, 0, 2).unwrap();
        install_root_ep(&mut cs, &mut pools, 0, 2); // unrelated new occupant
        install_child(&mut cs, &mut pools, (0, 2), (0, 4)); // new occupant's child
        revoke(&mut cs, &mut pools, 0, 2).unwrap();

        assert!(
            cs[0].slots[4].is_empty(),
            "the new occupant's own child is swept"
        );

        assert!(
            !cs[0].slots[3].is_empty(),
            "old child is not the new cap's descendant"
        );
        assert!(!cs[0].slots[1].is_empty(), "root untouched");
    }

    #[test]
    fn delete_refuses_empty_slots_and_out_of_range_procs_without_changes() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 0, 1);
        let before = cs[0].generations[2];
        assert_eq!(
            delete(&mut cs, &mut pools, 0, 2),
            Err(KernelError::InvalidArgument)
        );
        assert_eq!(cs[0].generations[2], before, "refused delete bumps nothing");
        assert_eq!(
            delete(&mut cs, &mut pools, MAX_PROCS as u8, 0),
            Err(KernelError::InvalidArgument)
        );
    }

    #[test]
    fn revoke_empty_slot_errors() {
        let (mut cs, mut pools) = fresh();
        assert_eq!(
            revoke(&mut cs, &mut pools, 0, 1),
            Err(KernelError::InvalidArgument)
        );
    }

    #[test]
    fn revoke_out_of_range_proc_errors() {
        let (mut cs, mut pools) = fresh();
        assert_eq!(
            revoke(&mut cs, &mut pools, MAX_PROCS as u8, 0),
            Err(KernelError::InvalidArgument)
        );
    }

    // ---- refcount primitives ----

    #[test]
    fn dec_refcount_deallocates_at_zero() {
        let (_, mut pools) = fresh();
        let idx = pools.endpoints.alloc(Endpoint::new()).unwrap();
        inc_refcount(&mut pools, ObjectKind::Endpoint, idx);
        inc_refcount(&mut pools, ObjectKind::Endpoint, idx);
        dec_refcount(&mut pools, ObjectKind::Endpoint, idx);
        assert!(pools.endpoints.is_allocated(idx));
        dec_refcount(&mut pools, ObjectKind::Endpoint, idx);
        assert!(!pools.endpoints.is_allocated(idx));
    }

    // ---- socket lifetime (INV-26) ----

    /// A Socket with one cap, as `net_socket_create` leaves it.
    fn socket_with_one_cap(pools: &mut ObjectPools, handle: u32) -> u16 {
        let idx = pools.sockets.alloc(Socket::new(0, handle)).unwrap();
        inc_refcount(pools, ObjectKind::Socket, idx);
        idx
    }

    #[test]
    fn socket_losing_its_last_cap_stays_until_taken() {
        let (_, mut pools) = fresh();
        let idx = socket_with_one_cap(&mut pools, 3);
        dec_refcount(&mut pools, ObjectKind::Socket, idx);
        // Still allocated: the driver handle must not be forgotten.
        assert!(pools.sockets.is_allocated(idx));
        assert_eq!(take_capless_socket(&mut pools), Some(3));
        assert!(!pools.sockets.is_allocated(idx));
        assert_eq!(take_capless_socket(&mut pools), None);
    }

    #[test]
    fn socket_with_a_remaining_cap_is_not_taken() {
        let (_, mut pools) = fresh();
        let idx = socket_with_one_cap(&mut pools, 3);
        // A copy: two caps name the socket; dropping one keeps it.
        inc_refcount(&mut pools, ObjectKind::Socket, idx);
        dec_refcount(&mut pools, ObjectKind::Socket, idx);
        assert_eq!(take_capless_socket(&mut pools), None);
        assert!(pools.sockets.is_allocated(idx));
    }

    #[test]
    fn take_drains_every_capless_socket_and_only_those() {
        let (_, mut pools) = fresh();
        let a = socket_with_one_cap(&mut pools, 0);
        let live = socket_with_one_cap(&mut pools, 1);
        let b = socket_with_one_cap(&mut pools, 2);
        dec_refcount(&mut pools, ObjectKind::Socket, a);
        dec_refcount(&mut pools, ObjectKind::Socket, b);
        let mut taken = [
            take_capless_socket(&mut pools),
            take_capless_socket(&mut pools),
        ];
        taken.sort();
        assert_eq!(taken, [Some(0), Some(2)]);
        assert_eq!(take_capless_socket(&mut pools), None);
        assert!(pools.sockets.is_allocated(live));
    }

    #[test]
    fn revoking_a_net_cap_leaves_its_sockets_capless_not_lost() {
        let (mut cs, mut pools) = fresh();
        // Tenant 2 holds a Net cap at slot 2 and a Socket cap derived
        // from it at slot 8 — the shape `net_socket_create` builds.
        let net_idx = pools.nets.alloc(crate::objects::Net::new(0)).unwrap();
        inc_refcount(&mut pools, ObjectKind::Net, net_idx);
        let net_cap = Cap {
            badge: 0,
            parent: CapId::ROOT,
            generation: 0,
            pool_index: net_idx,
            kind: ObjectKind::Net,
            rights: CAP_RIGHT_READ | CAP_RIGHT_WRITE,
        };
        cs[2].slots[2] = net_cap;
        let sock_idx = socket_with_one_cap(&mut pools, 3);
        cs[2].slots[8] = Cap {
            badge: 0,
            parent: CapId::new(2, 2, 0),
            generation: 0,
            pool_index: sock_idx,
            kind: ObjectKind::Socket,
            rights: CAP_RIGHT_READ | CAP_RIGHT_WRITE,
        };

        revoke(&mut cs, &mut pools, 2, 2).unwrap();

        assert!(
            cs[2].slots[8].is_empty(),
            "cascade must clear the socket cap"
        );
        assert_eq!(take_capless_socket(&mut pools), Some(3));
    }

    #[test]
    fn refcount_ops_on_unallocated_index_are_noops() {
        let (_, mut pools) = fresh();
        // Neither call may panic or allocate anything.
        inc_refcount(&mut pools, ObjectKind::Endpoint, 7);
        dec_refcount(&mut pools, ObjectKind::Endpoint, 7);
        assert!(!pools.endpoints.is_allocated(7));
    }
}
