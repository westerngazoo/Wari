// SPDX-License-Identifier: AGPL-3.0-only
//! The operations that change the capability derivation tree —
//! [`insert`], [`delete`], [`revoke`] — and the object refcount
//! primitives they drive.
//!
//! Revoking a cap invalidates that cap **and every descendant** of it
//! in the derivation tree. Every function here takes the CSpace array
//! and object pools as `&mut` arguments instead of reaching for the
//! kernel's statics (B-3 slice 3, `docs/kernel-host-testing-design.md`);
//! the kernel binding (`kernel/src/cap/revoke.rs`) passes
//! `storage::{cspaces(), object_pools()}`.
//!
//! ## The tree (ADR-006, option A)
//!
//! A cap names its parent in `Cap::parent` (slot and generation,
//! INV-17); `crate::tree` keeps the downward links — first child and
//! doubly linked siblings — for every slot. With both directions
//! explicit:
//!
//! | operation | cost | how |
//! |-----------|------|-----|
//! | [`insert`] | O(1) | push the new cap at the head of its parent's child list |
//! | [`delete`] | O(children) | splice the children into the parent's list in the deleted cap's place (PM-88) |
//! | [`revoke`] | O(subtree) | stackless post-order walk over the links |
//!
//! None of them depends on `MAX_PROCS` or on how many caps exist
//! outside the subtree. The scan these replace — repeat a full pass over
//! all `MAX_PROCS × 256` slots until no new descendant appears — cost
//! 1.06 ms on the host for a 254-link chain and is kept, unchanged, as
//! the test oracle (`crate::oracle`).
//!
//! ## Deleting one cap without breaking the tree (PM-88)
//!
//! Deleting a cap hands its children to its own parent before the slot
//! empties, so a revoke of any ancestor still reaches them. This is the
//! guarantee seL4's mapping database gives (`cteDelete` unlinks a node
//! from the depth-ordered MDB list, so its children stay below the
//! grandparent and `Revoke` on any ancestor still reaches them).
//!
//! ## Atomicity
//!
//! Every operation runs to completion under INV-1 (single-hart kernel,
//! interrupts masked during S-mode trap service). No other code path
//! observes a half-spliced list.

#![allow(clippy::doc_lazy_continuation)]

use wari_error::KernelError;

use crate::cspace::{CSpace, CSPACE_SLOTS, EPOCH_RETIRED, MAX_PROCS};
use crate::objects::ObjectPools;
use crate::tree::{self, SlotRef};
use crate::types::{Cap, ObjectKind};

// ─────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────

/// Install `cap` at `(proc_id, slot)` and link it into the derivation
/// tree under the cap its `parent` names (or as a root).
///
/// The cap is built by the caller — with [`Cap::derive`] for a mint,
/// by hand for a root or a Socket — and this function only places it;
/// rights and kind rules (INV-10, INV-16) are `derive`'s.
///
/// # Contract
///
/// - **Preconditions**: none beyond the types; everything is checked.
/// - **Postcondition on success**: the slot holds `cap` with its
///   `generation` field set to the slot's current generation, and the
///   cap is the first child of its parent (a root sits in no list).
///   The object's refcount is unchanged: callers bump it with
///   [`inc_refcount`], as before.
/// - **Errors**: `InvalidArgument`, changing nothing, if `proc_id` is
///   out of range, the slot is occupied or retired
///   ([`crate::cspace::GENERATION_RETIRED`]), `cap` is empty, or
///   `cap.parent` names no live cap — out of range, empty, or a slot
///   re-occupied since the reference was taken (INV-17). A cap is never
///   installed as an orphan.
/// - **Panics**: never.
///
/// Cost: O(1).
///
/// # Example
///
/// ```
/// use wari_cap::cspace::{CSpace, MAX_PROCS};
/// use wari_cap::revoke::insert;
/// use wari_cap::types::{Cap, CapId, ObjectKind, CAP_RIGHT_READ};
/// let mut cs = [const { CSpace::new() }; MAX_PROCS];
/// let root = Cap { badge: 0, parent: CapId::ROOT,
///                  pool_index: 0, kind: ObjectKind::EventLog, rights: CAP_RIGHT_READ };
/// insert(&mut cs, 0, 1, root).unwrap();
/// let child = Cap::derive(&root, cs[0].cap_id(0, 1), CAP_RIGHT_READ, 0).unwrap();
/// insert(&mut cs, 0, 2, child).unwrap();
/// // A parent reference to an empty slot is refused.
/// let orphan = Cap::derive(&root, CapId::new(0, 9, 0, 0), CAP_RIGHT_READ, 0).unwrap();
/// assert!(insert(&mut cs, 0, 3, orphan).is_err());
/// ```
pub fn insert(
    cs: &mut [CSpace; MAX_PROCS],
    proc_id: u8,
    slot: u8,
    cap: Cap,
) -> Result<(), KernelError> {
    if (proc_id as usize) >= MAX_PROCS {
        return Err(KernelError::InvalidArgument);
    }
    let Some(parent) = tree::slot_of(cap.parent) else {
        return cs[proc_id as usize].insert_root(slot, cap);
    };
    let (pp, ps) = (parent.proc_id() as usize, parent.slot() as usize);
    if pp >= MAX_PROCS
        || cs[pp].slots[ps].is_empty()
        || cs[pp].cap_id(pp as u8, ps as u8) != cap.parent
    {
        return Err(KernelError::InvalidArgument);
    }
    let space = &mut cs[proc_id as usize];
    if cap.is_empty() || !space.accepts_a_cap(slot) {
        return Err(KernelError::InvalidArgument);
    }
    space.slots[slot as usize] = cap;
    tree::attach_first(cs, parent, SlotRef::new(proc_id, slot));
    Ok(())
}

/// Revoke the cap at `(proc_id, slot)` and every descendant.
///
/// # Contract
///
/// - **Precondition**: none; bounds are checked here (INV-18).
/// - **Postcondition on success**:
///   - The cap at `(proc_id, slot)` and every descendant are empty,
///     with no links; the target is unlinked from its parent's list.
///   - Every cleared slot's generation counter has been bumped.
///   - Every kernel object whose refcount dropped to zero has been
///     returned to its pool — except Sockets, which are left capless
///     for [`take_capless_socket`] (INV-26).
/// - **Errors**: `KernelError::InvalidArgument` if the initial slot
///   is empty or out of range; nothing is changed. Also if the links
///   were corrupted (a cycle, a child with no parent — INV-33 rules
///   both out): the walk stops, leaving the target in place.
/// - **Panics**: never.
///
/// Cost: O(size of the subtree), with no stack: the walk descends
/// along first-child links and clears each leaf it reaches, so every
/// cap is entered once and cleared once (at most two steps per cap).
pub fn revoke(
    cs: &mut [CSpace; MAX_PROCS],
    pools: &mut ObjectPools,
    proc_id: u8,
    slot: u8,
) -> Result<(), KernelError> {
    if (proc_id as usize) >= MAX_PROCS || cs[proc_id as usize].slots[slot as usize].is_empty() {
        return Err(KernelError::InvalidArgument);
    }
    let target = SlotRef::new(proc_id, slot);
    let mut cur = target;
    // A well-formed walk takes at most 2·n − 1 steps for n caps. The
    // bound only matters if the tree were corrupted into a cycle: then
    // the walk stops instead of hanging the hart with interrupts masked.
    let mut reached_target_as_leaf = false;
    for _ in 0..MAX_WALK_STEPS {
        let first = tree::link(cs, cur).first_child;
        if !first.is_nil() {
            cur = first;
            continue;
        }
        if cur == target {
            reached_target_as_leaf = true;
            break;
        }
        // `cur` is a leaf strictly below `target`, so it has a parent;
        // `None` would mean a corrupted tree: stop rather than guess.
        let Some(up) = tree::parent_of(cs, cur) else {
            break;
        };
        tree::detach(cs, cur);
        remove(cs, pools, cur);
        cur = up;
    }
    if !reached_target_as_leaf {
        // Only a corrupted tree gets here. Keep the target (and what is
        // left below it) linked rather than strand its children.
        return Err(KernelError::InvalidArgument);
    }
    tree::detach(cs, target);
    remove(cs, pools, target);
    Ok(())
}

/// Upper bound on `revoke`'s walk: two steps per cap that can exist.
const MAX_WALK_STEPS: usize = 2 * MAX_PROCS * CSPACE_SLOTS;

/// Revoke every cap `proc_id` holds — each with its whole subtree, in
/// whatever CSpace the descendants sit — leaving its CSpace vacant for
/// the next process given that proc id.
///
/// This is what a process's death does to its authority: nothing it
/// held, and nothing anyone derived from what it held, survives it
/// (seL4 deletes a dying thread's CSpace the same way, cap by cap —
/// `finaliseCap` on the CNode). Caps the process *received* are leaves
/// or subtrees under someone else's cap: revoking them here takes only
/// the process's own branch and leaves the giver's cap in place.
///
/// **Not for the kernel's own proc id.** Every cap in the system
/// derives from an authority the kernel holds in proc 0, so tearing
/// that CSpace down revokes all of them. This function does not refuse
/// it — which proc ids may die is the caller's policy.
///
/// # Contract
///
/// - **Precondition**: none; bounds are checked here.
/// - **Postcondition on success**:
///   - `cs[proc_id]` is vacant ([`CSpace::is_vacant`]): no slot holds a
///     cap, so no link in any CSpace names one of its slots.
///   - **No generation counter anywhere was lowered**; every slot that
///     was emptied had its counter bumped (INV-17). The CSpace is *not*
///     reset to `CSpace::new()`: a stale `CapId` from the old occupant
///     can never match a cap of the new one.
///   - Every object whose refcount reached zero is back in its pool —
///     Sockets excepted, which stay capless for
///     [`take_capless_socket`] (INV-26); the caller runs that drain
///     next.
/// - **Errors**: `InvalidArgument` if `proc_id` is out of range
///   (nothing changed), or if a cap could not be revoked because the
///   links are corrupted (INV-33 rules that out). In the second case
///   every other cap was still revoked, and the CSpace is **not**
///   vacant: the caller must not hand the proc id to anyone.
/// - **Panics**: never.
///
/// Cost: O(256 + caps revoked).
///
/// ```
/// use wari_cap::cspace::{CSpace, MAX_PROCS};
/// use wari_cap::objects::ObjectPools;
/// use wari_cap::revoke::{insert, teardown};
/// use wari_cap::types::{Cap, CapId, ObjectKind, CAP_RIGHT_READ};
/// let mut cs = [const { CSpace::new() }; MAX_PROCS];
/// let mut pools = ObjectPools::new();
/// let root = Cap { badge: 0, parent: CapId::ROOT,
///                  pool_index: 0, kind: ObjectKind::EventLog, rights: CAP_RIGHT_READ };
/// insert(&mut cs, 3, 7, root).unwrap();
/// assert!(teardown(&mut cs, &mut pools, 3).is_ok());
/// assert!(cs[3].is_vacant());
/// assert_eq!(cs[3].generation(7), 1); // bumped, not reset
/// assert!(teardown(&mut cs, &mut pools, MAX_PROCS as u8).is_err());
/// ```
pub fn teardown(
    cs: &mut [CSpace; MAX_PROCS],
    pools: &mut ObjectPools,
    proc_id: u8,
) -> Result<(), KernelError> {
    if (proc_id as usize) >= MAX_PROCS {
        return Err(KernelError::InvalidArgument);
    }
    // `usize` loop: `0..CSPACE_SLOTS as u8` would be an empty range.
    for slot in 0..CSPACE_SLOTS {
        // An earlier revoke may already have emptied this slot (a cap
        // derived from another cap of the same process).
        if !cs[proc_id as usize].slots[slot].is_empty() {
            // A failure leaves the slot occupied; the check below
            // reports it once every other cap has been revoked.
            let _ = revoke(cs, pools, proc_id, slot as u8);
        }
    }
    if cs[proc_id as usize].is_vacant() {
        Ok(())
    } else {
        Err(KernelError::InvalidArgument)
    }
}

/// Clear the whole CSpace of `proc_id` for a new occupant of that proc
/// id, **only if** none of its caps is linked to another CSpace — no
/// parent outside it and no child outside it. Then no link anywhere
/// names one of its slots, and replacing it cannot leave a dangling
/// link (INV-33).
///
/// # Contract
///
/// - **Postcondition on success**: every slot is empty, every
///   generation is 0, there are no links, and the CSpace's epoch is one
///   higher. So no [`crate::types::CapId`] taken under the previous owner matches a
///   cap of the next one, even at the same slot and generation, and a
///   slot the previous owner retired
///   ([`crate::cspace::GENERATION_RETIRED`]) is usable again (INV-17).
///   Object refcounts are not touched: run [`teardown`] first.
/// - **Errors**: `InvalidArgument`, changing nothing, if `proc_id` is
///   out of range, any of its caps has a parent or a child in another
///   CSpace, or the epoch has reached
///   [`crate::cspace::EPOCH_RETIRED`] — that proc id can never be
///   given to another process.
/// - **Panics**: never.
///
/// Cost: O(256 + children of its caps).
///
/// ```
/// use wari_cap::cspace::{CSpace, MAX_PROCS};
/// use wari_cap::revoke::reset_isolated;
/// let mut cs = [const { CSpace::new() }; MAX_PROCS];
/// assert!(reset_isolated(&mut cs, 3).is_ok());
/// assert_eq!(cs[3].epoch(), 1);
/// assert!(reset_isolated(&mut cs, MAX_PROCS as u8).is_err());
/// ```
pub fn reset_isolated(cs: &mut [CSpace; MAX_PROCS], proc_id: u8) -> Result<(), KernelError> {
    if (proc_id as usize) >= MAX_PROCS {
        return Err(KernelError::InvalidArgument);
    }
    for slot in 0..CSPACE_SLOTS {
        let me = SlotRef::new(proc_id, slot as u8);
        if tree::parent_of(cs, me).is_some_and(|p| p.proc_id() != proc_id) {
            return Err(KernelError::InvalidArgument);
        }
        let mut c = tree::link(cs, me).first_child;
        while !c.is_nil() {
            if c.proc_id() != proc_id {
                return Err(KernelError::InvalidArgument);
            }
            c = tree::link(cs, c).next;
        }
    }
    let epoch = cs[proc_id as usize].epoch;
    if epoch >= EPOCH_RETIRED {
        return Err(KernelError::InvalidArgument);
    }
    cs[proc_id as usize] = CSpace::new();
    cs[proc_id as usize].epoch = epoch + 1;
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
///   - Every child of this cap now names this cap's parent and sits in
///     that parent's child list where this cap was — or is a root, if
///     this cap was a root.
///   - The slot is empty, without links, and its generation bumped
///     (INV-17).
///   - The object's refcount is decremented, freeing it at zero
///     (Sockets excepted, INV-26 — see [`dec_refcount`]).
///   - Returns the deleted cap's kind, so the caller can run the
///     INV-26 socket drain when it was a Socket.
/// - **Errors**: `KernelError::InvalidArgument` if the slot is out of
///   range or empty; nothing is changed.
/// - **Panics**: never.
///
/// Cost: O(number of children).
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
    let kind = cs[proc_id as usize].slots[slot as usize].kind;
    if matches!(kind, ObjectKind::Empty) {
        return Err(KernelError::InvalidArgument);
    }
    let node = SlotRef::new(proc_id, slot);
    tree::hand_children_up(cs, node);
    remove(cs, pools, node);
    Ok(kind)
}

/// Empty one occupied slot that is already out of the tree — no
/// children, in no sibling list: clear it, bump its generation, drop
/// the object reference.
fn remove(cs: &mut [CSpace; MAX_PROCS], pools: &mut ObjectPools, node: SlotRef) {
    let space = &mut cs[node.proc_id() as usize];
    let s = node.slot() as usize;
    let victim = space.slots[s];
    space.slots[s] = Cap::empty();
    space.links[s] = tree::Link::NONE;
    space.generations[s] = space.generations[s].saturating_add(1);
    dec_refcount(pools, victim.kind, victim.pool_index);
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
// Tests
// ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cspace::CSPACE_SLOTS;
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
        let root = Cap {
            badge: 0,
            parent: CapId::ROOT,
            pool_index: ep_idx,
            kind: ObjectKind::Endpoint,
            rights: CAP_RIGHT_READ | CAP_RIGHT_WRITE | CAP_RIGHT_GRANT,
        };
        insert(cs, proc_id, slot, root).unwrap();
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
        let parent_cap = cs[pp as usize].slots[ps as usize];
        let parent_id = cs[pp as usize].cap_id(pp, ps);
        let child_cap = Cap::derive(&parent_cap, parent_id, CAP_RIGHT_READ, 0).unwrap();
        inc_refcount(pools, child_cap.kind, child_cap.pool_index);
        insert(cs, child.0, child.1, child_cap).unwrap();
    }

    fn well_formed(cs: &[CSpace; MAX_PROCS]) {
        if let Err(e) = crate::tree::check(cs) {
            panic!("tree broken: {e}");
        }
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
        let second = Cap {
            badge: 0,
            parent: CapId::ROOT,
            pool_index: ep_idx,
            kind: ObjectKind::Endpoint,
            rights: CAP_RIGHT_READ,
        };
        insert(&mut cs, 1, 1, second).unwrap();
        inc_refcount(&mut pools, ObjectKind::Endpoint, ep_idx);

        revoke(&mut cs, &mut pools, 0, 1).unwrap();

        assert!(cs[0].slots[1].is_empty());
        assert!(!cs[1].slots[1].is_empty());
        assert!(pools.endpoints.is_allocated(ep_idx));
        assert_eq!(pools.endpoints.get(ep_idx).unwrap().refcount, 1);
    }

    /// INV-17 anti-ABA at the only place a stale parent reference can
    /// still enter: a `CapId` taken before its slot was emptied and
    /// re-occupied. `insert` refuses it, so no orphan is ever placed
    /// and no revoke has to tell one apart.
    #[test]
    fn insert_refuses_a_stale_or_dangling_parent_reference() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 0, 1);
        let parent = cs[0].get(1);
        let stale = cs[0].cap_id(0, 1);
        revoke(&mut cs, &mut pools, 0, 1).unwrap();
        install_root_ep(&mut cs, &mut pools, 0, 1); // same slot, new occupant
        let child = Cap::derive(&parent, stale, CAP_RIGHT_READ, 0).unwrap();
        assert_eq!(
            insert(&mut cs, 1, 3, child),
            Err(KernelError::InvalidArgument)
        );
        // A reference to an empty slot or an impossible proc fares no better.
        let dangling = Cap::derive(&parent, CapId::new(0, 9, 0, 0), CAP_RIGHT_READ, 0).unwrap();
        assert_eq!(
            insert(&mut cs, 1, 3, dangling),
            Err(KernelError::InvalidArgument)
        );
        let far = Cap::derive(
            &parent,
            CapId::new(MAX_PROCS as u8, 0, 0, 0),
            CAP_RIGHT_READ,
            0,
        )
        .unwrap();
        assert_eq!(
            insert(&mut cs, 1, 3, far),
            Err(KernelError::InvalidArgument)
        );
        assert!(cs[1].get(3).is_empty(), "nothing placed");
        well_formed(&cs);
    }

    #[test]
    fn insert_refuses_occupied_slots_empty_caps_and_bad_procs() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 0, 1);
        let root = cs[0].get(1);
        let id = cs[0].cap_id(0, 1);
        let child = Cap::derive(&root, id, CAP_RIGHT_READ, 0).unwrap();
        assert_eq!(
            insert(&mut cs, 0, 1, child),
            Err(KernelError::InvalidArgument)
        );
        assert_eq!(
            insert(&mut cs, MAX_PROCS as u8, 1, child),
            Err(KernelError::InvalidArgument)
        );
        let mut empty = child;
        empty.kind = ObjectKind::Empty;
        assert_eq!(
            insert(&mut cs, 0, 2, empty),
            Err(KernelError::InvalidArgument)
        );
        assert_eq!(cs[0].get(1).parent, CapId::ROOT, "occupant untouched");
        well_formed(&cs);
    }

    /// Revoking one child takes its subtree and leaves its siblings —
    /// before and after it in the list — linked under the parent.
    #[test]
    fn revoking_a_middle_sibling_keeps_the_others_linked() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 0, 1);
        for s in [2, 3, 4] {
            install_child(&mut cs, &mut pools, (0, 1), (0, s));
        }
        install_child(&mut cs, &mut pools, (0, 3), (1, 9));
        revoke(&mut cs, &mut pools, 0, 3).unwrap();
        assert!(cs[0].get(3).is_empty() && cs[1].get(9).is_empty());
        assert!(!cs[0].get(2).is_empty() && !cs[0].get(4).is_empty());
        well_formed(&cs);
        revoke(&mut cs, &mut pools, 0, 1).unwrap();
        assert!([2, 4].iter().all(|&s| cs[0].get(s).is_empty()));
        well_formed(&cs);
    }

    /// Deleting a cap in the middle of a sibling list splices its
    /// children into that exact place.
    #[test]
    fn delete_splices_children_between_the_siblings() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 0, 1);
        for s in [2, 3, 4] {
            install_child(&mut cs, &mut pools, (0, 1), (0, s));
        }
        install_child(&mut cs, &mut pools, (0, 3), (0, 5));
        install_child(&mut cs, &mut pools, (0, 3), (2, 6));
        delete(&mut cs, &mut pools, 0, 3).unwrap();
        well_formed(&cs);
        let root_id = cs[0].cap_id(0, 1);
        assert_eq!(cs[0].get(5).parent, root_id);
        assert_eq!(cs[2].get(6).parent, root_id);
        revoke(&mut cs, &mut pools, 0, 1).unwrap();
        assert!([2, 4, 5].iter().all(|&s| cs[0].get(s).is_empty()));
        assert!(cs[2].get(6).is_empty());
        well_formed(&cs);
    }

    /// The deepest tree a CSpace array can hold — one chain through
    /// every slot of every CSpace — revokes completely, with no stack
    /// growth: the walk is iterative.
    #[test]
    fn revoke_clears_a_chain_through_every_slot() {
        let (mut cs, mut pools) = fresh();
        let ep_idx = install_root_ep(&mut cs, &mut pools, 0, 0);
        let mut prev = (0u8, 0u8);
        for i in 1..MAX_PROCS * CSPACE_SLOTS {
            let next = ((i / CSPACE_SLOTS) as u8, (i % CSPACE_SLOTS) as u8);
            install_child(&mut cs, &mut pools, prev, next);
            prev = next;
        }
        well_formed(&cs);
        revoke(&mut cs, &mut pools, 0, 0).unwrap();
        assert!(cs.iter().all(|c| (0..=255u8).all(|s| c.get(s).is_empty())));
        assert!(!pools.endpoints.is_allocated(ep_idx));
        well_formed(&cs);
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
        let root_id = cs[0].cap_id(0, 1);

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

    #[test]
    fn reset_isolated_clears_a_self_contained_cspace() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 2, 1);
        install_child(&mut cs, &mut pools, (2, 1), (2, 5));
        delete(&mut cs, &mut pools, 2, 5).unwrap(); // generation 1 at (2,5)
        assert_eq!(reset_isolated(&mut cs, 2), Ok(()));
        assert!((0..=255u8).all(|s| cs[2].get(s).is_empty() && cs[2].generation(s) == 0));
        assert_eq!(cs[2].epoch(), 1);
        well_formed(&cs);
    }

    /// The attack the epoch closes: the generations start again at 0
    /// for the next owner, so a reference from the previous owner names
    /// the same slot **and the same generation** as the new cap. Only
    /// the epoch tells them apart.
    #[test]
    fn a_reference_from_the_previous_owner_never_matches_the_next() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 2, 1);
        let stale = cs[2].cap_id(2, 1);
        teardown(&mut cs, &mut pools, 2).unwrap();
        reset_isolated(&mut cs, 2).unwrap();

        install_root_ep(&mut cs, &mut pools, 2, 1);
        let new_cap = cs[2].get(1);
        let current = cs[2].cap_id(2, 1);
        assert_eq!(
            (stale.slot(), stale.generation()),
            (current.slot(), current.generation()),
            "same slot, same generation"
        );
        assert_ne!(stale, current);
        let forged = Cap::derive(&new_cap, stale, CAP_RIGHT_READ, 0).unwrap();
        assert_eq!(
            insert(&mut cs, 4, 4, forged),
            Err(KernelError::InvalidArgument)
        );
        // The current reference works.
        let child = Cap::derive(&new_cap, current, CAP_RIGHT_READ, 0).unwrap();
        assert_eq!(insert(&mut cs, 4, 4, child), Ok(()));
        well_formed(&cs);
    }

    /// A tenant that saturates one of its slots retires it for itself
    /// only: the next owner of the proc id gets every slot back.
    #[test]
    fn a_slot_retired_by_one_owner_is_usable_by_the_next() {
        let (mut cs, mut pools) = fresh();
        cs[3].generations[2] = crate::cspace::GENERATION_RETIRED;
        assert!(!cs[3].accepts_a_cap(2));
        teardown(&mut cs, &mut pools, 3).unwrap();
        reset_isolated(&mut cs, 3).unwrap();
        assert!(cs[3].accepts_a_cap(2));
        install_root_ep(&mut cs, &mut pools, 3, 2);
        well_formed(&cs);
    }

    /// A CSpace whose epoch saturated is retired: it is refused rather
    /// than wrapped to an epoch an old reference could name.
    #[test]
    fn reset_isolated_refuses_a_retired_epoch() {
        let (mut cs, _pools) = fresh();
        cs[5].epoch = EPOCH_RETIRED - 1;
        assert_eq!(reset_isolated(&mut cs, 5), Ok(()));
        assert_eq!(cs[5].epoch(), EPOCH_RETIRED);
        cs[5].generations[9] = 4;
        assert_eq!(
            reset_isolated(&mut cs, 5),
            Err(KernelError::InvalidArgument)
        );
        assert_eq!(
            (cs[5].epoch(), cs[5].generation(9)),
            (EPOCH_RETIRED, 4),
            "nothing changed"
        );
    }

    /// A CSpace linked to another one is refused, either way round:
    /// replacing it would leave the other CSpace's links naming its
    /// slots, and a later revoke would walk into the new occupant.
    #[test]
    fn reset_isolated_refuses_a_cspace_linked_to_another() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 0, 1);
        install_child(&mut cs, &mut pools, (0, 1), (2, 5)); // parent outside 2
        install_root_ep(&mut cs, &mut pools, 3, 1);
        install_child(&mut cs, &mut pools, (3, 1), (4, 7)); // child outside 3
        assert_eq!(
            reset_isolated(&mut cs, 2),
            Err(KernelError::InvalidArgument)
        );
        assert_eq!(
            reset_isolated(&mut cs, 3),
            Err(KernelError::InvalidArgument)
        );
        assert!(
            !cs[2].get(5).is_empty() && !cs[3].get(1).is_empty(),
            "nothing changed"
        );
        well_formed(&cs);
    }

    // ---- teardown (PM-111) ----

    /// Everything the dying process holds goes — roots, caps it was
    /// given, caps it derived for itself and for others — and nothing
    /// else does.
    #[test]
    fn teardown_revokes_all_the_process_held_and_all_derived_from_it() {
        let (mut cs, mut pools) = fresh();
        // The dying process (2) owns an endpoint and handed caps on it
        // to 3, which handed one on to 4.
        let own = install_root_ep(&mut cs, &mut pools, 2, 1);
        install_child(&mut cs, &mut pools, (2, 1), (2, 9));
        install_child(&mut cs, &mut pools, (2, 1), (3, 5));
        install_child(&mut cs, &mut pools, (3, 5), (4, 5));
        // It also holds a cap the kernel (0) gave it, with a sibling
        // given to 3 and a child it derived for 4.
        let given = install_root_ep(&mut cs, &mut pools, 0, 1);
        install_child(&mut cs, &mut pools, (0, 1), (2, 255));
        install_child(&mut cs, &mut pools, (0, 1), (3, 6));
        install_child(&mut cs, &mut pools, (2, 255), (4, 6));

        assert_eq!(teardown(&mut cs, &mut pools, 2), Ok(()));

        assert!(cs[2].is_vacant());
        for gone in [(3, 5), (4, 5), (4, 6)] {
            assert!(cs[gone.0].get(gone.1).is_empty(), "{gone:?} outlived 2");
        }
        assert!(!cs[0].get(1).is_empty(), "the giver keeps its cap");
        assert!(!cs[3].get(6).is_empty(), "a sibling grant is untouched");
        assert!(pools.endpoints.get(own).is_none(), "its endpoint is freed");
        assert_eq!(pools.endpoints.get(given).unwrap().refcount, 2);
        well_formed(&cs);
    }

    /// C3: the CSpace is handed on with its generations, so a reference
    /// to a cap of the dead process never matches one of the next.
    #[test]
    fn teardown_never_lowers_a_generation_so_a_stale_reference_stays_dead() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 2, 1);
        install_child(&mut cs, &mut pools, (2, 1), (2, 5));
        delete(&mut cs, &mut pools, 2, 5).unwrap();
        install_child(&mut cs, &mut pools, (2, 1), (2, 5)); // generation 1
        let stale = cs[2].cap_id(2, 1);
        let before = cs[2].generations;

        teardown(&mut cs, &mut pools, 2).unwrap();

        for (s, was) in before.iter().enumerate() {
            assert!(cs[2].generations[s] >= *was, "slot {s} went back");
        }
        assert_eq!((cs[2].generation(1), cs[2].generation(5)), (1, 2));
        // The next occupant of proc 2 installs a cap in the same slot;
        // a child naming the old one is refused.
        let ep = install_root_ep(&mut cs, &mut pools, 2, 1);
        let new_cap = cs[2].get(1);
        assert_eq!(new_cap.pool_index, ep);
        let forged = Cap::derive(&new_cap, stale, CAP_RIGHT_READ, 0).unwrap();
        assert_eq!(
            insert(&mut cs, 4, 4, forged),
            Err(KernelError::InvalidArgument)
        );
    }

    #[test]
    fn teardown_of_a_vacant_cspace_or_a_bad_proc_changes_nothing() {
        let (mut cs, mut pools) = fresh();
        let ep = install_root_ep(&mut cs, &mut pools, 1, 1);
        assert_eq!(teardown(&mut cs, &mut pools, 2), Ok(()));
        assert_eq!(
            teardown(&mut cs, &mut pools, MAX_PROCS as u8),
            Err(KernelError::InvalidArgument)
        );
        assert_eq!(
            teardown(&mut cs, &mut pools, u8::MAX),
            Err(KernelError::InvalidArgument)
        );
        assert_eq!(pools.endpoints.get(ep).unwrap().refcount, 1);
        assert!((0..MAX_PROCS).all(|p| p == 1 || cs[p].is_vacant()));
        assert_eq!(cs[2].generations, [0; CSPACE_SLOTS]);
    }

    /// A full CSpace — every slot, the last included — is emptied.
    #[test]
    fn teardown_empties_a_full_cspace() {
        let (mut cs, mut pools) = fresh();
        let ep = install_root_ep(&mut cs, &mut pools, 0, 1);
        for s in 0..CSPACE_SLOTS {
            install_child(&mut cs, &mut pools, (0, 1), (5, s as u8));
        }
        assert_eq!(teardown(&mut cs, &mut pools, 5), Ok(()));
        assert!(cs[5].is_vacant());
        assert_eq!(cs[5].generations, [1; CSPACE_SLOTS]);
        assert_eq!(pools.endpoints.get(ep).unwrap().refcount, 1);
        well_formed(&cs);
    }

    /// Sockets a dead process held are left capless for the INV-26
    /// drain, not freed with the handle lost.
    #[test]
    fn teardown_leaves_the_sockets_capless_for_the_drain() {
        let (mut cs, mut pools) = fresh();
        let sock = socket_with_one_cap(&mut pools, 77);
        let cap = Cap {
            badge: 0,
            parent: CapId::ROOT,
            pool_index: sock,
            kind: ObjectKind::Socket,
            rights: CAP_RIGHT_READ | CAP_RIGHT_WRITE,
        };
        insert(&mut cs, 6, 8, cap).unwrap();
        teardown(&mut cs, &mut pools, 6).unwrap();
        assert_eq!(take_capless_socket(&mut pools), Some(77));
        assert_eq!(take_capless_socket(&mut pools), None);
    }

    /// A slot whose generation saturated is retired: `insert` refuses
    /// it rather than give two occupants the same generation.
    #[test]
    fn insert_refuses_a_retired_slot() {
        let (mut cs, mut pools) = fresh();
        install_root_ep(&mut cs, &mut pools, 0, 1);
        cs[3].generations[4] = crate::cspace::GENERATION_RETIRED - 1;
        install_child(&mut cs, &mut pools, (0, 1), (3, 4));
        revoke(&mut cs, &mut pools, 3, 4).unwrap();
        assert_eq!(cs[3].generation(4), crate::cspace::GENERATION_RETIRED);
        let p = cs[0].get(1);
        let child = Cap::derive(&p, CapId::new(0, 1, 0, 0), CAP_RIGHT_READ, 0).unwrap();
        assert_eq!(
            insert(&mut cs, 3, 4, child),
            Err(KernelError::InvalidArgument)
        );
        assert!(cs[3].get(4).is_empty());
        well_formed(&cs);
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
            pool_index: net_idx,
            kind: ObjectKind::Net,
            rights: CAP_RIGHT_READ | CAP_RIGHT_WRITE,
        };
        insert(&mut cs, 2, 2, net_cap).unwrap();
        let sock_idx = socket_with_one_cap(&mut pools, 3);
        let socket_cap = Cap {
            badge: 0,
            parent: CapId::new(2, 2, 0, 0),
            pool_index: sock_idx,
            kind: ObjectKind::Socket,
            rights: CAP_RIGHT_READ | CAP_RIGHT_WRITE,
        };
        insert(&mut cs, 2, 8, socket_cap).unwrap();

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
