// SPDX-License-Identifier: AGPL-3.0-only
//! Kani harnesses for the cap-primitive layer.
//!
//! This module is **only compiled under `#[cfg(kani)]`** so a stock
//! `cargo build` / `cargo check` does not need the Kani toolchain
//! installed. To run the proofs:
//!
//! ```bash
//! cargo install --locked kani-verifier
//! cargo kani setup
//! cargo kani --harness <harness_name>
//! ```
//!
//! ## What's proved here (PR 1 scope)
//!
//! Each `#[kani::proof]` below corresponds to one numbered claim in
//! `docs/cap-system-design.md` §8.3 and to an `INV-N` in
//! `docs/invariants.md`. The harnesses use `kani::any()` to range
//! over all possible inputs (modulo declared assumptions) and assert
//! the postcondition holds.
//!
//! Harnesses outside PR 1's scope (revocation cascade termination;
//! generation counter monotonicity across mint+delete state machines)
//! land in PR 2 and PR 3 as the operations they verify land.
//!
//! ## Why the proofs ship in the same PR as the code
//!
//! The Wari thesis is auditability + formal-verification readiness.
//! Deferring proofs to a hypothetical Phase-4 verification track
//! turns "verified" into a marketing word. Shipping the harnesses
//! now means the spec is the proof and any change to the underlying
//! function that breaks the proof is caught at the next CI run.

#![cfg(kani)]
#![allow(dead_code)]

use crate::types::{Cap, CapId, ObjectKind, CAP_RIGHTS_PHASE_1B_MASK};

// ─────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────

/// Build an arbitrary non-empty parent cap that satisfies Phase-1b
/// shape constraints (kind in the four valid variants, rights inside
/// the Phase-1b mask). Used by harnesses that need a "valid parent".
fn arbitrary_non_empty_parent() -> Cap {
    let kind_disc: u8 = kani::any();
    kani::assume(kind_disc >= 1 && kind_disc <= 4);
    // SAFETY-equivalent (Kani-verified): kind_disc ∈ {1,2,3,4} matches
    // the Endpoint/Notification/Untyped/Frame discriminants of
    // ObjectKind, so the cast is in-range.
    let kind = match kind_disc {
        1 => ObjectKind::Endpoint,
        2 => ObjectKind::Notification,
        3 => ObjectKind::Untyped,
        _ => ObjectKind::Frame,
    };
    let rights: u8 = kani::any();
    kani::assume(rights & !CAP_RIGHTS_PHASE_1B_MASK == 0);
    let pool_index: u16 = kani::any();
    kani::assume(pool_index != u16::MAX);

    Cap {
        badge: kani::any(),
        parent: CapId::ROOT,
        generation: kani::any(),
        pool_index,
        kind,
        rights,
    }
}

/// An arbitrary `CapId` inside `CapId::new`'s documented precondition
/// (`proc_id < MAX_PROCS`; every `u8` slot is in range). Without the
/// bound Kani picks (255, 255, u16::MAX), which encodes `CapId::ROOT`
/// and trips the constructor's collision `debug_assert!` — a state no
/// real cap can reach.
fn arbitrary_cap_id() -> CapId {
    let proc_id: u8 = kani::any();
    kani::assume((proc_id as usize) < MAX_PROCS);
    CapId::new(proc_id, kani::any(), kani::any())
}

// ─────────────────────────────────────────────────────────────────
// INV-10: Capability Monotonicity
// ─────────────────────────────────────────────────────────────────

/// **INV-10**: For any successful derivation, the child's rights are
/// a subset of the parent's. Equivalently, `child.rights & !parent.
/// rights == 0`.
///
/// This is the load-bearing soundness property of the cap system.
/// If this proof ever fails, a Tier-1 process could mint a child cap
/// with rights its parent did not hold — a privilege-escalation
/// soundness bug.
#[kani::proof]
fn derive_preserves_rights_monotonicity() {
    let parent = arbitrary_non_empty_parent();
    let parent_id = arbitrary_cap_id();
    let requested_rights: u8 = kani::any();
    let badge: u32 = kani::any();

    if let Ok(child) = Cap::derive(&parent, parent_id, requested_rights, badge) {
        // Postcondition: rights are a subset of the parent's.
        assert!(child.rights & !parent.rights == 0);
        // Stronger postcondition: rights equal exactly the request
        // (the function does not silently widen).
        assert!(child.rights == requested_rights);
    }
}

/// **INV-10 negative case**: any request with a bit set that the
/// parent does not hold MUST fail. We assume `requested_rights`
/// strictly exceeds parent rights and assert `derive` returns Err.
#[kani::proof]
fn derive_rejects_rights_amplification() {
    let parent = arbitrary_non_empty_parent();
    let parent_id = arbitrary_cap_id();
    let requested_rights: u8 = kani::any();
    kani::assume(requested_rights & !CAP_RIGHTS_PHASE_1B_MASK == 0);
    // The interesting case: child requests at least one bit the
    // parent does not have.
    kani::assume(requested_rights & !parent.rights != 0);

    let result = Cap::derive(&parent, parent_id, requested_rights, kani::any());
    assert!(result.is_err());
}

// ─────────────────────────────────────────────────────────────────
// INV-15: Forgery Prevention (reserved-bit rejection)
// ─────────────────────────────────────────────────────────────────

/// **INV-15**: a request with any reserved (Phase 2+) bit set MUST
/// be rejected. This prevents userspace from probing for or
/// constructing caps with rights the kernel does not yet model.
#[kani::proof]
fn derive_rejects_reserved_rights_bits() {
    let parent = arbitrary_non_empty_parent();
    let parent_id = arbitrary_cap_id();
    let requested_rights: u8 = kani::any();
    // The interesting case: at least one reserved bit (4..=7) is set.
    kani::assume(requested_rights & !CAP_RIGHTS_PHASE_1B_MASK != 0);

    let result = Cap::derive(&parent, parent_id, requested_rights, kani::any());
    assert!(result.is_err());
}

// ─────────────────────────────────────────────────────────────────
// INV-16: Derivation Chain Integrity (kind + pool preservation)
// ─────────────────────────────────────────────────────────────────

/// **INV-16**: a successfully derived child has the same `kind`
/// and `pool_index` as its parent. The mint operation never
/// retargets the underlying kernel object.
#[kani::proof]
fn derive_preserves_kind_and_pool_index() {
    let parent = arbitrary_non_empty_parent();
    let parent_id = arbitrary_cap_id();
    let requested_rights: u8 = kani::any();

    if let Ok(child) = Cap::derive(&parent, parent_id, requested_rights, kani::any()) {
        assert!(child.kind as u8 == parent.kind as u8);
        assert!(child.pool_index == parent.pool_index);
    }
}

/// **INV-16 ancillary**: the child's `parent` field is the
/// `parent_id` argument supplied by the caller. (The mint syscall
/// in PR 3 is responsible for computing parent_id correctly; this
/// harness verifies the pure-function contract.)
#[kani::proof]
fn derive_records_parent_id() {
    let parent = arbitrary_non_empty_parent();
    let parent_id = arbitrary_cap_id();
    let requested_rights: u8 = kani::any();

    if let Ok(child) = Cap::derive(&parent, parent_id, requested_rights, kani::any()) {
        assert!(child.parent == parent_id);
    }
}

// ─────────────────────────────────────────────────────────────────
// Empty parent rejection
// ─────────────────────────────────────────────────────────────────

/// Deriving from an empty cap MUST fail. There is no kernel object
/// behind an empty slot to take a capability over.
#[kani::proof]
fn derive_rejects_empty_parent() {
    let parent = Cap::empty();
    let parent_id = arbitrary_cap_id();
    let result = Cap::derive(&parent, parent_id, kani::any(), kani::any());
    assert!(result.is_err());
}

// ─────────────────────────────────────────────────────────────────
// Layout sanity (compile-time-equivalent at proof time)
// ─────────────────────────────────────────────────────────────────

/// The `Cap` struct must be exactly 16 bytes for the layout
/// committed in the design doc. A change in field order or type
/// that breaks this is caught here before any code reaches main.
#[kani::proof]
fn cap_size_is_16_bytes() {
    assert!(core::mem::size_of::<Cap>() == 16);
}

/// **INV-15** (badges): a child of a badged parent carries the
/// parent's badge whatever badge was requested; a kind that does not
/// carry badges never gets one. Ranges over every non-empty kind,
/// Net included. The assumption is the state the kernel maintains:
/// only Endpoint and Net caps are ever badged (roots are installed
/// with badge 0, and `derive` is the only other source).
#[kani::proof]
fn derive_never_rebadges() {
    let kind = match kani::any::<u8>() % 7 {
        0 => ObjectKind::Endpoint,
        1 => ObjectKind::Notification,
        2 => ObjectKind::Untyped,
        3 => ObjectKind::Frame,
        4 => ObjectKind::Net,
        5 => ObjectKind::Socket,
        _ => ObjectKind::EventLog,
    };
    let mut parent = arbitrary_non_empty_parent();
    parent.kind = kind;
    parent.badge = kani::any();
    kani::assume(parent.badge == 0 || matches!(kind, ObjectKind::Endpoint | ObjectKind::Net));
    let parent_id = arbitrary_cap_id();
    let rights: u8 = kani::any();
    let badge: u32 = kani::any();
    if let Ok(child) = Cap::derive(&parent, parent_id, rights, badge) {
        if parent.badge != 0 {
            assert!(child.badge == parent.badge);
        } else if !matches!(parent.kind, ObjectKind::Endpoint | ObjectKind::Net) {
            assert!(child.badge == 0);
        }
    }
}

/// `CapId` must be exactly 4 bytes (it wraps a `u32`).
#[kani::proof]
fn capid_size_is_4_bytes() {
    assert!(core::mem::size_of::<CapId>() == 4);
}

// ─────────────────────────────────────────────────────────────────
// CapId encoding round-trip
// ─────────────────────────────────────────────────────────────────

/// `CapId::new(p, s, g).proc_id() == p` etc., for all in-range
/// inputs. The kernel relies on these accessors to recover (proc,
/// slot, generation) from a stored CapId during the revocation
/// walk; if encoding/decoding desynchronizes, parent-chain matches
/// silently fail.
#[kani::proof]
fn capid_round_trips() {
    let proc_id: u8 = kani::any();
    let slot: u8 = kani::any();
    let gen: u16 = kani::any();
    // Avoid the ROOT collision corner case (handled by debug_assert
    // at construction time).
    kani::assume(!(proc_id == u8::MAX && slot == u8::MAX && gen == u16::MAX));

    let id = CapId::new(proc_id, slot, gen);
    assert!(id.proc_id() == proc_id);
    assert!(id.slot() == slot);
    assert!(id.generation() == gen);
    assert!(!id.is_root());
}

// ─────────────────────────────────────────────────────────────────
// ADR-006: the linked derivation tree
// ─────────────────────────────────────────────────────────────────
//
// Each harness runs every tree of `TREE_NODES` caps — node 0 a root,
// every later node a child of an earlier one, placed in fixed slots
// spread over different CSpaces and the extreme proc / slot — applies
// one operation to every node in turn, and checks the operation's
// postcondition on every node. Trees this small already contain every
// local shape the splices distinguish: first, middle and last sibling,
// leaf, chain, fan-out, cross-CSpace links.
//
// Running them needs CBMC to track the 256-entry slot arrays field by
// field (its default stops at 64 elements):
//
//     cargo kani -p wari-cap -Z unstable-options \
//         --harness proofs::<name> --exact \
//         --cbmc-args --max-field-sensitivity-array-size 256
//
// About 7 minutes for insert and 28 each for revoke and delete on an
// Apple M-series laptop.
//
// The shapes and targets are enumerated, not drawn with `kani::any()`.
// The domain is the same — all 6 shapes × all 4 targets — and Kani
// still checks every path for panics, overflow and out-of-bounds
// access; the root's rights and badge stay symbolic, since they never
// index the tree. Both measures are needed: with a symbolic shape, or
// with the default field sensitivity, every link the operations follow
// is a symbolic read of the 4 096-slot state, and CBMC did not finish
// even the insert harness in 20 minutes (MiniSat or CaDiCaL).

use crate::cspace::{CSpace, MAX_PROCS};
use crate::objects::{Endpoint, ObjectPools};
use crate::revoke::{delete, insert, revoke, teardown};
use crate::tree::{self, Link, SlotRef};

const TREE_NODES: usize = 4;
const AT: [(u8, u8); TREE_NODES] = [(0, 1), (0, 2), (1, 3), ((MAX_PROCS - 1) as u8, 255)];

/// Number of trees of `TREE_NODES` nodes where each node's parent is
/// an earlier node: 1 · 2 · 3.
const SHAPES: usize = 6;

/// The parent of every node in tree number `s` (< `SHAPES`). Node 1
/// hangs from 0; node 2 from `s % 2`; node 3 from `s / 2`. The root's
/// entry is unused.
fn shape(s: usize) -> [usize; TREE_NODES] {
    [0, 0, s % 2, s / 2]
}

/// Insert the tree described by `parent` (from `shape`).
fn build_tree(cs: &mut [CSpace; MAX_PROCS], pools: &mut ObjectPools, parent: &[usize; TREE_NODES]) {
    let ep = pools.endpoints.alloc(Endpoint::new()).unwrap();
    let rights: u8 = kani::any();
    kani::assume(rights & !CAP_RIGHTS_PHASE_1B_MASK == 0);
    let root = Cap {
        badge: kani::any(),
        parent: CapId::ROOT,
        generation: 0,
        pool_index: ep,
        kind: ObjectKind::Endpoint,
        rights,
    };
    insert(cs, AT[0].0, AT[0].1, root).unwrap();
    for i in 1..TREE_NODES {
        let (pp, ps) = AT[parent[i]];
        let id = CapId::new(pp, ps, cs[pp as usize].generation(ps));
        let child = Cap::derive(&cs[pp as usize].get(ps), id, 0, 0).unwrap();
        insert(cs, AT[i].0, AT[i].1, child).unwrap();
    }
}

fn descends_from(parent: &[usize; TREE_NODES], mut i: usize, ancestor: usize) -> bool {
    for _ in 0..TREE_NODES {
        if i == ancestor {
            return true;
        }
        if i == 0 {
            return false;
        }
        i = parent[i];
    }
    false
}

fn slot(i: usize) -> SlotRef {
    SlotRef::new(AT[i].0, AT[i].1)
}

/// The child list of `i`, checked doubly linked; returns the members.
fn children(cs: &[CSpace; MAX_PROCS], i: usize) -> [bool; TREE_NODES] {
    let mut seen = [false; TREE_NODES];
    let mut prev = SlotRef::NIL;
    let mut c = tree::link(cs, slot(i)).first_child;
    for _ in 0..TREE_NODES {
        if c.is_nil() {
            break;
        }
        assert!(tree::link(cs, c).prev == prev);
        let k = (0..TREE_NODES).position(|k| slot(k) == c).unwrap();
        assert!(!seen[k], "a node listed twice");
        seen[k] = true;
        prev = c;
        c = tree::link(cs, c).next;
    }
    assert!(c.is_nil(), "a child list longer than the tree");
    seen
}

/// Insert builds exactly the tree it was given: every node is listed
/// under its parent and nowhere else, and the root is in no list.
#[kani::proof]
#[kani::unwind(8)]
fn insert_links_each_cap_under_its_parent() {
    for s in 0..SHAPES {
        let mut cs = [const { CSpace::new() }; MAX_PROCS];
        let mut pools = ObjectPools::new();
        let parent = shape(s);
        build_tree(&mut cs, &mut pools, &parent);
        for i in 0..TREE_NODES {
            let listed = children(&cs, i);
            for k in 1..TREE_NODES {
                assert!(listed[k] == (parent[k] == i));
            }
            assert!(!listed[0]);
        }
    }
}

/// Revoke empties exactly the subtree of its target — every other cap
/// keeps its slot and its place — and leaves no link behind.
///
/// Unwind bound: revoke's walk takes up to 2·n − 1 = 7 iterations on
/// n = 4 caps, and Kani needs one more than the iterations it unrolls;
/// the shape loop (6) fits under the same bound.
#[kani::proof]
#[kani::unwind(9)]
fn revoke_empties_exactly_the_subtree() {
    for s in 0..SHAPES {
        for t in 0..TREE_NODES {
            let mut cs = [const { CSpace::new() }; MAX_PROCS];
            let mut pools = ObjectPools::new();
            let parent = shape(s);
            build_tree(&mut cs, &mut pools, &parent);
            revoke(&mut cs, &mut pools, AT[t].0, AT[t].1).unwrap();
            for i in 0..TREE_NODES {
                let gone = cs[AT[i].0 as usize].get(AT[i].1).is_empty();
                assert!(gone == descends_from(&parent, i, t));
                if gone {
                    assert!(tree::link(&cs, slot(i)) == Link::NONE);
                } else {
                    let listed = children(&cs, i);
                    for k in 1..TREE_NODES {
                        let alive = !descends_from(&parent, k, t);
                        assert!(listed[k] == (alive && parent[k] == i));
                    }
                }
            }
        }
    }
}

/// Delete removes one cap and hands its children to its parent (PM-88):
/// they are listed there and name it; nothing else moves.
#[kani::proof]
#[kani::unwind(8)]
fn delete_hands_the_children_to_the_grandparent() {
    for s in 0..SHAPES {
        for d in 0..TREE_NODES {
            let mut cs = [const { CSpace::new() }; MAX_PROCS];
            let mut pools = ObjectPools::new();
            let parent = shape(s);
            build_tree(&mut cs, &mut pools, &parent);
            let d_parent_id = cs[AT[d].0 as usize].get(AT[d].1).parent;
            delete(&mut cs, &mut pools, AT[d].0, AT[d].1).unwrap();
            assert!(cs[AT[d].0 as usize].get(AT[d].1).is_empty());
            assert!(tree::link(&cs, slot(d)) == Link::NONE);
            for k in 1..TREE_NODES {
                if k != d && parent[k] == d {
                    assert!(cs[AT[k].0 as usize].get(AT[k].1).parent == d_parent_id);
                }
            }
            for i in 0..TREE_NODES {
                if i == d {
                    continue;
                }
                let listed = children(&cs, i);
                for k in 1..TREE_NODES {
                    let new_parent = if parent[k] == d && d != 0 {
                        parent[d]
                    } else {
                        parent[k]
                    };
                    let expect = k != d && !(parent[k] == d && d == 0) && new_parent == i;
                    assert!(listed[k] == expect);
                }
            }
        }
    }
}

/// Teardown (PM-111) leaves the dead process without a cap, takes with
/// it exactly the caps derived from one of its own — in any CSpace —
/// and never lowers a generation: every emptied slot's counter went up
/// by one, every other one is unchanged. So the next process given that
/// proc id inherits nothing, and no reference to the old one's caps
/// matches (INV-17, INV-34).
///
/// `AT` puts nodes 0 and 1 in proc 0, node 2 in proc 1 and node 3 in
/// the last proc, so the three procs torn down cover: the process that
/// owns the root (everything goes), one holding a derived cap with or
/// without children elsewhere, and one holding only a leaf. Only the
/// four slots in use are read back; `is_vacant` over 256 slots is
/// covered by the host tests.
///
/// Unwind bound: as for revoke, plus the 256-slot scan in `teardown`.
#[kani::proof]
#[kani::unwind(257)]
fn teardown_empties_the_cspace_and_never_lowers_a_generation() {
    const DYING: [u8; 3] = [0, 1, (MAX_PROCS - 1) as u8];
    for s in 0..SHAPES {
        for d in 0..DYING.len() {
            let dying = DYING[d];
            let mut cs = [const { CSpace::new() }; MAX_PROCS];
            let mut pools = ObjectPools::new();
            let parent = shape(s);
            build_tree(&mut cs, &mut pools, &parent);
            let mut before = [0u16; TREE_NODES];
            for i in 0..TREE_NODES {
                before[i] = cs[AT[i].0 as usize].generation(AT[i].1);
            }
            assert!(teardown(&mut cs, &mut pools, dying).is_ok());
            for i in 0..TREE_NODES {
                let mut doomed = false;
                for k in 0..TREE_NODES {
                    doomed |= AT[k].0 == dying && descends_from(&parent, i, k);
                }
                let gone = cs[AT[i].0 as usize].get(AT[i].1).is_empty();
                assert!(gone == doomed);
                let now = cs[AT[i].0 as usize].generation(AT[i].1);
                assert!(now == before[i] + u16::from(gone));
                if gone {
                    assert!(tree::link(&cs, slot(i)) == Link::NONE);
                } else {
                    let listed = children(&cs, i);
                    for k in 1..TREE_NODES {
                        let mut k_doomed = false;
                        for j in 0..TREE_NODES {
                            k_doomed |= AT[j].0 == dying && descends_from(&parent, k, j);
                        }
                        assert!(listed[k] == (!k_doomed && parent[k] == i));
                    }
                }
            }
        }
    }
}
