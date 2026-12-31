// SPDX-License-Identifier: AGPL-3.0-only
//! Per-process capability space (CSpace) — the slot array a process
//! holds its capabilities in.
//!
//! In Phase 1b a CSpace is a flat array of 256 slots, one page in
//! size. Each slot is a 16-byte `Cap`. Slot indices are `u8` (0..256
//! exclusive); userspace addresses caps by slot index (`CPtr`).
//!
//! ## Layout (`#[repr(C)]`)
//!
//! ```text
//!   offset  size       field
//!   ──────  ─────────  ─────────────
//!   0       4096       slots: [Cap; 256]
//!   4096    512        generations: [u16; 256]
//!   4608    1536       links: [Link; 256]   (derivation tree, ADR-006)
//!   6144    4          epoch: u32           (owners so far, INV-17)
//!   6148    4          padding (alignment of `Cap`)
//! ```
//!
//! Total: 6 152 bytes. The generations live here and nowhere else: a
//! cap does not carry a copy of its slot's generation, and a reference
//! to a cap ([`CapId`]) is built from this table
//! ([`CSpace::cap_id`]).
//!
//! ## Why a flat single-level CSpace
//!
//! seL4 uses a multi-level guarded CSpace so a process can hold
//! tens of thousands of caps with logarithmic lookup. Wari's
//! Phase-1b workloads (a single-digit number of Tier-1 instances,
//! each holding fewer than 32 caps in practice) do not approach
//! that scale, and a flat 256-slot CSpace fits in one page with
//! constant-time indexing. When and if a Wari workload grows past
//! 256 caps per process, the migration to multi-level is local to
//! this module — no syscall ABI change.
//!
//! ## Invariants enforced here
//!
//! - **INV-18** (CSpace Slot Index Bounds): slot indices are `u8`
//!   and `CSPACE_SLOTS` is 256, so every index is in range by type.
//! - **INV-33** (the derivation tree is written only by `wari-cap`):
//!   `slots`, `generations` and `links` are private to this crate.
//!   Outside it a CSpace is read with [`CSpace::get`] and
//!   [`CSpace::generation`] and written only through
//!   [`CSpace::insert_root`] and `wari_cap::revoke::{insert, delete,
//!   revoke}`, which keep the links exact.

#![allow(clippy::doc_lazy_continuation)]

use wari_error::KernelError;

use crate::tree::Link;
use crate::types::{Cap, CapId, ObjectKind};

/// Number of slots in a CSpace. Chosen so a CSpace's slot array
/// fits in exactly one 4 KiB page (256 × 16 = 4 096 bytes).
pub const CSPACE_SLOTS: usize = 256;

/// Maximum number of processes Phase 1b supports. Each process
/// owns one CSpace. This bound shows up in `CapId`'s 8-bit proc-id
/// field (which can express 256 procs) — Phase 1b tightens to 16
/// for memory-budget reasons; future expansion is a constant change
/// here, not an ABI change.
pub const MAX_PROCS: usize = 16;

/// The generation at which a slot is **retired**: it holds no cap and
/// never will again.
///
/// A slot's counter goes up by one each time it empties and saturates
/// here. One more occupant would carry the same generation as the next
/// one after it, and a stale `CapId` naming the first would match the
/// second — the ABA that INV-17 rules out. So a slot that reaches this
/// value stops accepting caps instead of wrapping to 0 (the same choice
/// as a saturating reference count: lose the resource, keep the
/// guarantee).
///
/// 65 535 installs into one slot of one CSpace are needed to retire it.
pub const GENERATION_RETIRED: u16 = u16::MAX;

/// The epoch at which a CSpace is **retired**: it cannot be given to
/// another process (`wari_cap::revoke::reset_isolated` refuses).
///
/// The same choice as [`GENERATION_RETIRED`], one level up: a counter
/// that wrapped would let a reference from an old owner match a cap of
/// a new one. The bound is 24 bits, not 32, because the kernel will
/// stamp the same counter into IPC badges next to the 8-bit proc id
/// (`badge = epoch << 8 | proc_id`), and a badge is a `u32`.
///
/// 16 777 215 processes must be given one proc id to retire it.
pub const EPOCH_RETIRED: u32 = (1 << 24) - 1;

/// Per-process capability table.
///
/// Constructed at process spawn, emptied at process exit by
/// `wari_cap::revoke::teardown`.
#[repr(C)]
pub struct CSpace {
    /// The capability slots. Index by `u8` (slot < CSPACE_SLOTS).
    pub(crate) slots: [Cap; CSPACE_SLOTS],
    /// Per-slot generation counters. Bumped every time a slot
    /// transitions from occupied → empty → occupied (INV-17).
    pub(crate) generations: [u16; CSPACE_SLOTS],
    /// Per-slot derivation links: first child and siblings
    /// (`crate::tree`, ADR-006). Written only by `crate::tree` (INV-33).
    pub(crate) links: [Link; CSPACE_SLOTS],
    /// How many times this CSpace was reset for a new owner. Part of
    /// every [`CapId`] that names one of its slots (INV-17). Raised
    /// only by `wari_cap::revoke::reset_isolated`.
    pub(crate) epoch: u32,
}

impl CSpace {
    /// Construct a fresh CSpace with every slot empty and every
    /// generation counter at zero.
    ///
    /// `const fn` so a CSpace can appear in a `static` initializer
    /// without runtime work — useful for the global `[CSpace;
    /// MAX_PROCS]` array PR 2 introduces.
    pub const fn new() -> Self {
        Self {
            slots: [Cap::empty(); CSPACE_SLOTS],
            generations: [0; CSPACE_SLOTS],
            links: [Link::NONE; CSPACE_SLOTS],
            epoch: 0,
        }
    }

    /// A copy of the cap in `slot` (`Cap::empty()` if unoccupied).
    ///
    /// ```
    /// use wari_cap::cspace::CSpace;
    /// assert!(CSpace::new().get(255).is_empty());
    /// ```
    pub fn get(&self, slot: u8) -> Cap {
        self.slots[slot as usize]
    }

    /// Install a root cap (`parent == CapId::ROOT`: no derivation
    /// above it, so no other CSpace is touched) into an empty slot.
    ///
    /// # Contract
    ///
    /// - **Postcondition on success**: the slot holds `cap`; the cap
    ///   has no children and sits in no sibling list. The object's
    ///   refcount is the caller's business, as for every install.
    /// - **Errors**: `InvalidArgument`, changing nothing, if the slot
    ///   is occupied, `cap` is empty, or `cap.parent` is not `ROOT`
    ///   (a derived cap goes through `wari_cap::revoke::insert`, which
    ///   links it under its parent), or the slot is retired
    ///   ([`GENERATION_RETIRED`]).
    /// - **Panics**: never.
    ///
    /// ```
    /// use wari_cap::cspace::CSpace;
    /// use wari_cap::types::{Cap, CapId, ObjectKind, CAP_RIGHT_READ};
    /// let mut cs = CSpace::new();
    /// let cap = Cap { badge: 0, parent: CapId::ROOT,
    ///                 pool_index: 0, kind: ObjectKind::EventLog, rights: CAP_RIGHT_READ };
    /// assert!(cs.insert_root(4, cap).is_ok());
    /// assert!(cs.insert_root(4, cap).is_err()); // occupied
    /// ```
    pub fn insert_root(&mut self, slot: u8, cap: Cap) -> Result<(), KernelError> {
        let s = slot as usize;
        if cap.is_empty() || !cap.parent.is_root() || !self.accepts_a_cap(slot) {
            return Err(KernelError::InvalidArgument);
        }
        self.slots[s] = cap;
        Ok(())
    }

    /// Look up a slot by index. Returns `None` if `slot` is out of
    /// bounds; returns `Some(&Cap)` otherwise (the cap may itself
    /// be `empty()`).
    ///
    /// # Why this returns `Option<&Cap>` and not `Result<&Cap>`
    ///
    /// Out-of-bounds is a programming error in the kernel, not a
    /// runtime failure mode the kernel propagates. Syscall
    /// trampolines map `None` to `KernelError::InvalidArgument`
    /// before returning to userspace; internal kernel callers use
    /// `expect("slot validated")` because they have already
    /// bounds-checked.
    pub fn lookup(&self, slot: u8) -> Option<&Cap> {
        let s = slot as usize;
        if s < CSPACE_SLOTS {
            Some(&self.slots[s])
        } else {
            // Unreachable because slot is u8 and CSPACE_SLOTS = 256.
            // Kept as a hard structural barrier so a future widening
            // of `slot` past u8 surfaces here rather than producing
            // an out-of-bounds index.
            None
        }
    }

    /// `true` if the slot at `slot` holds a cap of exactly `kind`.
    ///
    /// An unoccupied slot has kind `Empty`, so asking for any real
    /// kind there is `false`. Used at tenant teardown to find the
    /// caps of one kind a dead process still holds.
    ///
    /// ```
    /// use wari_cap::cspace::CSpace;
    /// use wari_cap::types::ObjectKind;
    /// let cs = CSpace::new();
    /// assert!(!cs.holds(8, ObjectKind::Socket)); // nothing minted
    /// assert!(cs.holds(8, ObjectKind::Empty));
    /// ```
    pub fn holds(&self, slot: u8, kind: ObjectKind) -> bool {
        match self.lookup(slot) {
            Some(c) => c.kind == kind,
            None => false,
        }
    }

    /// `true` if the slot at `slot` exists and holds a non-empty cap.
    /// `false` if the slot is empty or out of bounds.
    pub fn is_occupied(&self, slot: u8) -> bool {
        match self.lookup(slot) {
            Some(c) => !c.is_empty(),
            None => false,
        }
    }

    /// Read the generation counter for a slot. Returns 0 for
    /// out-of-bounds (no real slot has a generation, so the value is
    /// safe nonsense).
    pub fn generation(&self, slot: u8) -> u16 {
        let s = slot as usize;
        if s < CSPACE_SLOTS {
            self.generations[s]
        } else {
            0
        }
    }

    /// How many times this CSpace was reset for a new owner
    /// (`wari_cap::revoke::reset_isolated`).
    ///
    /// ```
    /// use wari_cap::cspace::CSpace;
    /// assert_eq!(CSpace::new().epoch(), 0);
    /// ```
    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    /// The reference that names the cap `slot` holds now, given that
    /// this is the CSpace of `proc_id`: slot, its generation and this
    /// CSpace's epoch. It stops matching as soon as the slot is emptied
    /// or the CSpace is given to another process (INV-17).
    ///
    /// # Contract
    ///
    /// - **Precondition**: `self` is the CSpace of `proc_id`. The
    ///   table does not know its own index, so a wrong `proc_id` gives
    ///   a reference that names another CSpace's slot.
    /// - **Errors / panics**: none; an out-of-range `slot` cannot be
    ///   expressed.
    ///
    /// ```
    /// use wari_cap::cspace::{CSpace, MAX_PROCS};
    /// use wari_cap::revoke::{delete, insert};
    /// use wari_cap::objects::ObjectPools;
    /// use wari_cap::types::{Cap, CapId, ObjectKind, CAP_RIGHT_READ};
    /// let mut cs = [const { CSpace::new() }; MAX_PROCS];
    /// let mut pools = ObjectPools::new();
    /// let root = Cap { badge: 0, parent: CapId::ROOT,
    ///                  pool_index: 0, kind: ObjectKind::EventLog, rights: CAP_RIGHT_READ };
    /// insert(&mut cs, 3, 7, root).unwrap();
    /// let id = cs[3].cap_id(3, 7);
    /// assert_eq!((id.proc_id(), id.slot(), id.generation(), id.epoch()), (3, 7, 0, 0));
    /// // Rejected use: once the slot is emptied the reference is stale.
    /// delete(&mut cs, &mut pools, 3, 7).unwrap();
    /// insert(&mut cs, 3, 7, root).unwrap();
    /// assert_ne!(cs[3].cap_id(3, 7), id);
    /// ```
    pub fn cap_id(&self, proc_id: u8, slot: u8) -> CapId {
        CapId::new(proc_id, slot, self.generations[slot as usize], self.epoch)
    }

    /// `true` if a cap can be installed at `slot`: it is empty and not
    /// retired ([`GENERATION_RETIRED`]).
    ///
    /// ```
    /// use wari_cap::cspace::CSpace;
    /// use wari_cap::types::{Cap, CapId, ObjectKind, CAP_RIGHT_READ};
    /// let mut cs = CSpace::new();
    /// assert!(cs.accepts_a_cap(0));
    /// let cap = Cap { badge: 0, parent: CapId::ROOT,
    ///                 pool_index: 0, kind: ObjectKind::EventLog, rights: CAP_RIGHT_READ };
    /// cs.insert_root(0, cap).unwrap();
    /// assert!(!cs.accepts_a_cap(0)); // occupied
    /// ```
    pub fn accepts_a_cap(&self, slot: u8) -> bool {
        let s = slot as usize;
        self.slots[s].is_empty() && self.generations[s] != GENERATION_RETIRED
    }

    /// `true` if no slot holds a cap. Then no link anywhere names one
    /// of this CSpace's slots (INV-33: an empty slot has no links and
    /// is in no list), so it can be given to a new process — through
    /// `wari_cap::revoke::reset_isolated`, which starts a new epoch.
    ///
    /// ```
    /// use wari_cap::cspace::CSpace;
    /// use wari_cap::types::{Cap, CapId, ObjectKind, CAP_RIGHT_READ};
    /// let mut cs = CSpace::new();
    /// assert!(cs.is_vacant());
    /// let cap = Cap { badge: 0, parent: CapId::ROOT,
    ///                 pool_index: 0, kind: ObjectKind::EventLog, rights: CAP_RIGHT_READ };
    /// cs.insert_root(9, cap).unwrap();
    /// assert!(!cs.is_vacant());
    /// ```
    pub fn is_vacant(&self) -> bool {
        self.slots.iter().all(Cap::is_empty)
    }

    /// Find the first slot a cap can be installed in, returning its
    /// index. Retired slots are skipped.
    ///
    /// Used by mint / copy operations that let the kernel choose the
    /// target slot (rather than userspace specifying one). Linear
    /// scan; fine for 256 slots.
    pub fn find_empty(&self) -> Result<u8, KernelError> {
        for i in 0..CSPACE_SLOTS {
            if self.accepts_a_cap(i as u8) {
                return Ok(i as u8);
            }
        }
        Err(KernelError::OutOfHandles)
    }
}

impl Default for CSpace {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CapId, ObjectKind, CAP_RIGHT_READ, CAP_RIGHT_WRITE};

    fn occupied_cap(kind: ObjectKind) -> Cap {
        Cap {
            badge: 0,
            parent: CapId::ROOT,
            pool_index: 5,
            kind,
            rights: CAP_RIGHT_READ | CAP_RIGHT_WRITE,
        }
    }

    // ---- size + layout ----

    #[test]
    fn cspace_slots_pack_to_one_page() {
        // 256 slots × 16 bytes = 4096 = exactly one 4 KiB page.
        assert_eq!(core::mem::size_of::<[Cap; CSPACE_SLOTS]>(), 4096);
    }

    #[test]
    fn cspace_total_size_fits_two_pages() {
        // 4096 (slots) + 512 (generations) + 1536 (links) + 4 (epoch)
        // + 4 (padding) = 6152.
        assert_eq!(core::mem::size_of::<CSpace>(), 6152);
    }

    // ---- new / default ----

    #[test]
    fn fresh_cspace_is_all_empty() {
        let cs = CSpace::new();
        for i in 0..CSPACE_SLOTS {
            assert!(cs.slots[i].is_empty());
            assert_eq!(cs.generations[i], 0);
        }
    }

    #[test]
    fn default_equals_new() {
        let cs = CSpace::default();
        for slot in &cs.slots {
            assert!(slot.is_empty());
        }
    }

    // ---- lookup / get / insert_root ----

    #[test]
    fn lookup_empty_slot_returns_empty_cap() {
        let cs = CSpace::new();
        assert!(cs.lookup(0).unwrap().is_empty());
        assert!(cs.lookup(255).unwrap().is_empty());
    }

    #[test]
    fn lookup_occupied_slot_returns_cap() {
        let mut cs = CSpace::new();
        let c = occupied_cap(ObjectKind::Endpoint);
        cs.slots[42] = c;
        let looked_up = cs.lookup(42).unwrap();
        assert_eq!(looked_up.kind, ObjectKind::Endpoint);
        assert_eq!(looked_up.pool_index, 5);
    }

    // ---- is_occupied ----

    #[test]
    fn is_occupied_empty_slot_is_false() {
        let cs = CSpace::new();
        assert!(!cs.is_occupied(0));
        assert!(!cs.is_occupied(255));
    }

    #[test]
    fn is_occupied_filled_slot_is_true() {
        let mut cs = CSpace::new();
        cs.slots[12] = occupied_cap(ObjectKind::Endpoint);
        assert!(cs.is_occupied(12));
    }

    // ---- generation ----

    #[test]
    fn fresh_generation_is_zero() {
        let cs = CSpace::new();
        for s in 0..=255u8 {
            assert_eq!(cs.generation(s), 0);
        }
    }

    // ---- find_empty ----

    #[test]
    fn find_empty_returns_first_empty_slot() {
        let mut cs = CSpace::new();
        cs.slots[0] = occupied_cap(ObjectKind::Endpoint);
        cs.slots[1] = occupied_cap(ObjectKind::Frame);
        // slot 2 is still empty
        assert_eq!(cs.find_empty().unwrap(), 2);
    }

    #[test]
    fn find_empty_in_full_cspace_errors() {
        let mut cs = CSpace::new();
        for i in 0..CSPACE_SLOTS {
            cs.slots[i] = occupied_cap(ObjectKind::Endpoint);
        }
        assert_eq!(cs.find_empty(), Err(KernelError::OutOfHandles));
    }

    // ---- retired slots (INV-17) ----

    #[test]
    fn a_retired_slot_takes_no_cap_and_is_skipped() {
        let mut cs = CSpace::new();
        cs.generations[0] = GENERATION_RETIRED;
        assert!(!cs.accepts_a_cap(0));
        assert_eq!(
            cs.insert_root(0, occupied_cap(ObjectKind::Endpoint)),
            Err(KernelError::InvalidArgument)
        );
        assert!(cs.slots[0].is_empty(), "nothing was installed");
        assert_eq!(cs.find_empty().unwrap(), 1);
        // One below the limit is still usable: its occupant carries
        // 65 534, and emptying the slot then retires it.
        cs.generations[1] = GENERATION_RETIRED - 1;
        assert!(cs
            .insert_root(1, occupied_cap(ObjectKind::Endpoint))
            .is_ok());
    }

    #[test]
    fn a_retired_slot_does_not_keep_a_cspace_from_being_vacant() {
        let mut cs = CSpace::new();
        cs.generations[7] = GENERATION_RETIRED;
        assert!(cs.is_vacant());
        cs.slots[200] = occupied_cap(ObjectKind::Frame);
        assert!(!cs.is_vacant());
    }

    #[test]
    fn find_empty_in_fresh_cspace_returns_zero() {
        let cs = CSpace::new();
        assert_eq!(cs.find_empty().unwrap(), 0);
    }
}
