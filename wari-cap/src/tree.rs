// SPDX-License-Identifier: AGPL-3.0-only
//! The capability derivation tree's explicit links: the per-slot
//! first-child / next-sibling / previous-sibling references and the
//! O(1) splices that keep them consistent (ADR-006, option A).
//!
//! A cap's parent is still its `Cap::parent` field (slot *and*
//! generation, INV-17). What this module adds is the downward
//! direction, so the tree no longer has to be rediscovered by
//! scanning every slot of every CSpace:
//!
//! ```text
//!            P                 P.first_child ──► A
//!          / | \               A.next ──► B, B.prev ──► A
//!         A  B  C              B.next ──► C, C.prev ──► B
//!                              A.prev = C.next = NIL
//! ```
//!
//! Every link here is **exact**: it is rewritten by every operation
//! that changes the tree (`wari_cap::revoke::{insert, delete,
//! revoke}`), and nothing outside this crate can reach it (INV-33).
//! Links therefore carry no generation: a link never outlives the cap
//! it names.
//!
//! **Prior art**: the left-child right-sibling representation of a
//! general tree (Knuth, TAOCP vol. 1, §2.3.2), doubly linked among
//! siblings so a node unlinks in O(1); seL4's mapping database keeps
//! the same tree as a depth-ordered list with the same O(1) unlink
//! (`cteInsert` / `cteDelete`).

use crate::cspace::{CSpace, MAX_PROCS};
use crate::types::CapId;

/// The pair `(proc_id, slot)` packed into 16 bits, naming one CSpace
/// slot, or [`SlotRef::NIL`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlotRef(u16);

// `(255, 255)` packs to `u16::MAX`, the NIL sentinel. It names no real
// slot only while proc id 255 does not exist.
const _: () = assert!(MAX_PROCS <= 255, "SlotRef::NIL would alias proc 255");

impl SlotRef {
    /// No slot: the end of a sibling list, or a leaf's first child.
    pub(crate) const NIL: SlotRef = SlotRef(u16::MAX);

    /// Pack `(proc_id, slot)`. Precondition: `proc_id < MAX_PROCS`.
    pub(crate) const fn new(proc_id: u8, slot: u8) -> Self {
        SlotRef(((proc_id as u16) << 8) | slot as u16)
    }

    pub(crate) const fn proc_id(self) -> u8 {
        (self.0 >> 8) as u8
    }

    pub(crate) const fn slot(self) -> u8 {
        self.0 as u8
    }

    pub(crate) const fn is_nil(self) -> bool {
        self.0 == u16::MAX
    }
}

/// The three downward and sideways links of one slot. An empty slot,
/// and a root's sideways links, are all NIL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) first_child: SlotRef,
    pub(crate) next: SlotRef,
    pub(crate) prev: SlotRef,
}

impl Link {
    pub(crate) const NONE: Link = Link {
        first_child: SlotRef::NIL,
        next: SlotRef::NIL,
        prev: SlotRef::NIL,
    };
}

pub(crate) fn link(cs: &[CSpace; MAX_PROCS], r: SlotRef) -> Link {
    cs[r.proc_id() as usize].links[r.slot() as usize]
}

fn link_mut(cs: &mut [CSpace; MAX_PROCS], r: SlotRef) -> &mut Link {
    &mut cs[r.proc_id() as usize].links[r.slot() as usize]
}

/// The slot a `CapId` names, or `None` for `CapId::ROOT`. The
/// generation is dropped: callers use this only on parent references
/// the tree keeps current.
pub(crate) fn slot_of(id: CapId) -> Option<SlotRef> {
    if id.is_root() {
        None
    } else {
        Some(SlotRef::new(id.proc_id(), id.slot()))
    }
}

/// The parent slot of the cap at `node`, `None` for a root.
pub(crate) fn parent_of(cs: &[CSpace; MAX_PROCS], node: SlotRef) -> Option<SlotRef> {
    slot_of(cs[node.proc_id() as usize].slots[node.slot() as usize].parent)
}

/// Make `child` the first child of `parent`. O(1).
///
/// Precondition: `child` is in no sibling list (its sideways links
/// are NIL) and its cap already names `parent`.
pub(crate) fn attach_first(cs: &mut [CSpace; MAX_PROCS], parent: SlotRef, child: SlotRef) {
    let old_first = link(cs, parent).first_child;
    {
        let c = link_mut(cs, child);
        c.next = old_first;
        c.prev = SlotRef::NIL;
    }
    if !old_first.is_nil() {
        link_mut(cs, old_first).prev = child;
    }
    link_mut(cs, parent).first_child = child;
}

/// Unlink `node` from its parent's child list, leaving its own
/// children attached to it. O(1). A root is in no list, so this only
/// clears its (already NIL) sideways links.
pub(crate) fn detach(cs: &mut [CSpace; MAX_PROCS], node: SlotRef) {
    let l = link(cs, node);
    if l.prev.is_nil() {
        if let Some(p) = parent_of(cs, node) {
            link_mut(cs, p).first_child = l.next;
        }
    } else {
        link_mut(cs, l.prev).next = l.next;
    }
    if !l.next.is_nil() {
        link_mut(cs, l.next).prev = l.prev;
    }
    let n = link_mut(cs, node);
    n.next = SlotRef::NIL;
    n.prev = SlotRef::NIL;
}

/// Hand every child of `node` to `node`'s own parent, taking `node`'s
/// place in that parent's child list, and leave `node` with no links
/// at all. If `node` is a root its children become roots. O(children
/// of `node`): each child's `Cap::parent` is rewritten once.
///
/// This is PM-88's re-parenting, done as a splice.
pub(crate) fn hand_children_up(cs: &mut [CSpace; MAX_PROCS], node: SlotRef) {
    let grandparent_id = cs[node.proc_id() as usize].slots[node.slot() as usize].parent;
    let first = link(cs, node).first_child;
    let mut last = SlotRef::NIL;
    let mut c = first;
    while !c.is_nil() {
        cs[c.proc_id() as usize].slots[c.slot() as usize].parent = grandparent_id;
        last = c;
        c = link(cs, c).next;
    }

    if first.is_nil() {
        detach(cs, node);
    } else if grandparent_id.is_root() {
        // The children become roots: roots belong to no list.
        let mut c = first;
        while !c.is_nil() {
            let next = link(cs, c).next;
            let l = link_mut(cs, c);
            l.next = SlotRef::NIL;
            l.prev = SlotRef::NIL;
            c = next;
        }
        // `node` is a root itself: it sits in no list either.
    } else {
        // Replace `node` by the chain first..last in its sibling list.
        let n = link(cs, node);
        link_mut(cs, first).prev = n.prev;
        link_mut(cs, last).next = n.next;
        if n.prev.is_nil() {
            if let Some(gp) = slot_of(grandparent_id) {
                link_mut(cs, gp).first_child = first;
            }
        } else {
            link_mut(cs, n.prev).next = first;
        }
        if !n.next.is_nil() {
            link_mut(cs, n.next).prev = last;
        }
    }
    *link_mut(cs, node) = Link::NONE;
}

/// Check every structural property the links promise, for the tests
/// and the property test against the scan oracle. `Err` names the
/// first violation found.
///
/// 1. An empty slot has no links.
/// 2. A non-root cap's parent slot is occupied at the generation the
///    cap records (no orphan, INV-17).
/// 3. Every child list is doubly linked consistently, starts with a
///    NIL `prev`, and every member names the list's owner as parent.
/// 4. Every non-root cap appears in its parent's child list (exactly
///    once, which 3 and the node count imply), and a root is in none.
/// 5. Following parents from any cap reaches a root (no cycle).
#[cfg(any(test, kani))]
pub(crate) fn check(cs: &[CSpace; MAX_PROCS]) -> Result<(), &'static str> {
    use crate::cspace::CSPACE_SLOTS;
    let mut listed = 0usize;
    let mut non_roots = 0usize;
    for p in 0..MAX_PROCS {
        for s in 0..CSPACE_SLOTS {
            let me = SlotRef::new(p as u8, s as u8);
            let cap = cs[p].slots[s];
            let l = cs[p].links[s];
            if cap.is_empty() {
                if l != Link::NONE {
                    return Err("empty slot keeps links");
                }
                continue;
            }
            if let Some(ps) = slot_of(cap.parent) {
                non_roots += 1;
                if (ps.proc_id() as usize) >= MAX_PROCS {
                    return Err("parent out of range");
                }
                let parent = cs[ps.proc_id() as usize].slots[ps.slot() as usize];
                if parent.is_empty()
                    || cs[ps.proc_id() as usize].generations[ps.slot() as usize]
                        != cap.parent.generation()
                {
                    return Err("orphan: parent slot empty or re-occupied");
                }
            } else if !l.next.is_nil() || !l.prev.is_nil() {
                return Err("root sits in a sibling list");
            }
            // Walk my child list.
            let mut prev = SlotRef::NIL;
            let mut c = l.first_child;
            let mut steps = 0usize;
            while !c.is_nil() {
                steps += 1;
                if steps > MAX_PROCS * CSPACE_SLOTS {
                    return Err("child list does not end");
                }
                if (c.proc_id() as usize) >= MAX_PROCS {
                    return Err("child out of range");
                }
                if parent_of(cs, c) != Some(me) {
                    return Err("listed child names another parent");
                }
                if link(cs, c).prev != prev {
                    return Err("prev link inconsistent");
                }
                listed += 1;
                prev = c;
                c = link(cs, c).next;
            }
            // No cycle upward.
            let mut up = cap.parent;
            let mut depth = 0usize;
            while let Some(ps) = slot_of(up) {
                depth += 1;
                if depth > MAX_PROCS * CSPACE_SLOTS {
                    return Err("parent chain cycles");
                }
                up = cs[ps.proc_id() as usize].slots[ps.slot() as usize].parent;
            }
        }
    }
    if listed != non_roots {
        return Err("a non-root cap is missing from its parent's list");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_ref_round_trips_and_nil_is_not_a_real_slot() {
        let r = SlotRef::new(15, 255);
        assert_eq!((r.proc_id(), r.slot()), (15, 255));
        assert!(!r.is_nil());
        assert!(!SlotRef::new(0, 0).is_nil());
        assert!(SlotRef::NIL.is_nil());
    }

    #[test]
    fn slot_of_root_is_none() {
        assert_eq!(slot_of(CapId::ROOT), None);
        assert_eq!(slot_of(CapId::new(3, 9, 7)), Some(SlotRef::new(3, 9)));
    }
}
