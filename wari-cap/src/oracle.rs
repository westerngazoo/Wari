// SPDX-License-Identifier: AGPL-3.0-only
//! The scan-based derivation tree, kept as the test oracle for the
//! linked one (ADR-006: "the scan-based implementation kept as the
//! test oracle"), and the property test that holds the two together.
//!
//! The oracle reads only `Cap::parent` and the generations: it never
//! looks at the links. Its `revoke` is the pre-ADR-006 algorithm,
//! unchanged — repeat a pass over every slot of every CSpace, adding
//! any cap whose live parent is already in the revoke set, until a pass
//! adds nothing — and its `delete` is PM-88's scan re-parenting. Simple
//! enough to check by reading, slow enough (O(passes × all slots)) that
//! it was replaced.
//!
//! The property test applies the same random sequence of
//! insert / mint / copy / delete / revoke / teardown to two CSpace arrays, one
//! through `crate::revoke` and one through this oracle, and requires
//! identical slots, generations and object refcounts after every step,
//! plus a well-formed tree (`crate::tree::check`).

use crate::cspace::{CSpace, CSPACE_SLOTS, MAX_PROCS};
use crate::objects::ObjectPools;
use crate::revoke::dec_refcount;
use crate::types::{Cap, CapId};

// ─────────────────────────────────────────────────────────────────
// RevokeSet — fixed-size bitmap of (proc_id, slot) pairs
// ─────────────────────────────────────────────────────────────────

const REVOKE_BITS_WORDS: usize = (MAX_PROCS * CSPACE_SLOTS).div_ceil(64);

struct RevokeSet {
    bits: [u64; REVOKE_BITS_WORDS],
}

impl RevokeSet {
    const fn new() -> Self {
        Self {
            bits: [0; REVOKE_BITS_WORDS],
        }
    }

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
// The oracle operations
// ─────────────────────────────────────────────────────────────────

/// Place `cap` (slot already checked empty, parent already checked
/// live) with the slot's generation. No links. It does not know about
/// retired slots (`GENERATION_RETIRED`): the sequences are far too
/// short to saturate a counter, and the unit tests cover the refusal.
pub(crate) fn insert(cs: &mut [CSpace; MAX_PROCS], proc_id: u8, slot: u8, cap: Cap) {
    cs[proc_id as usize].slots[slot as usize] = cap;
}

/// PM-88's delete: re-parent by a full scan, then clear.
pub(crate) fn delete(cs: &mut [CSpace; MAX_PROCS], pools: &mut ObjectPools, proc_id: u8, slot: u8) {
    let victim = cs[proc_id as usize].slots[slot as usize];
    let me = CapId::new(
        proc_id,
        slot,
        cs[proc_id as usize].generations[slot as usize],
        cs[proc_id as usize].epoch,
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
}

/// The pre-ADR-006 revoke: fixed-point discovery, then clear.
pub(crate) fn revoke(cs: &mut [CSpace; MAX_PROCS], pools: &mut ObjectPools, proc_id: u8, slot: u8) {
    let mut set = RevokeSet::new();
    set.add(proc_id, slot);
    discover(cs, &mut set);
    clear(cs, pools, &set);
}

/// Tenant teardown as one set: every cap the process holds is a
/// revoke target at once, then a single discovery and a single clear.
/// Deliberately not the slot-by-slot loop `crate::revoke::teardown`
/// uses, so the two agree only if that loop is right.
#[cfg(test)]
pub(crate) fn teardown(cs: &mut [CSpace; MAX_PROCS], pools: &mut ObjectPools, proc_id: u8) {
    let mut set = RevokeSet::new();
    for slot in 0..CSPACE_SLOTS {
        if !cs[proc_id as usize].slots[slot].is_empty() {
            set.add(proc_id, slot as u8);
        }
    }
    discover(cs, &mut set);
    clear(cs, pools, &set);
}

// NOTE on loop bounds: indices iterate as `usize` and are cast to `u8`
// per element. `CSPACE_SLOTS` is 256 — exactly the u8 value space — so
// `0..CSPACE_SLOTS as u8` would truncate to an empty range. That bug
// shipped once in the pre-extraction kernel and made the cascade a
// no-op.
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
                if cap.is_empty() || cap.parent.is_root() {
                    continue;
                }
                let (pp, ps, pg, pe) = (
                    cap.parent.proc_id(),
                    cap.parent.slot(),
                    cap.parent.generation(),
                    cap.parent.epoch(),
                );
                // INV-17 anti-ABA: only a parent reference at the
                // slot's current generation, under the CSpace's
                // current owner, counts.
                if set.contains(pp, ps)
                    && cs[pp as usize].generations[ps as usize] == pg
                    && cs[pp as usize].epoch == pe
                {
                    set.add(p, s);
                    changed = true;
                }
            }
        }
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::{Endpoint, ENDPOINT_POOL_CAPACITY};
    use crate::revoke::{self, inc_refcount};
    use crate::tree;
    use crate::types::{ObjectKind, CAP_RIGHT_GRANT, CAP_RIGHT_READ, CAP_RIGHT_WRITE};

    // ---- RevokeSet ----

    #[test]
    fn revoke_set_starts_empty_and_isolates_bits() {
        let mut s = RevokeSet::new();
        for p in 0..MAX_PROCS {
            for i in 0..CSPACE_SLOTS {
                assert!(!s.contains(p as u8, i as u8));
            }
        }
        s.add(7, 100);
        s.add((MAX_PROCS - 1) as u8, (CSPACE_SLOTS - 1) as u8);
        assert!(s.contains(7, 100));
        assert!(!s.contains(7, 99) && !s.contains(7, 101) && !s.contains(8, 100));
        assert!(s.contains((MAX_PROCS - 1) as u8, (CSPACE_SLOTS - 1) as u8));
    }

    // ---- the property test ----

    /// xorshift64* (Vigna, "An experimental exploration of Marsaglia's
    /// xorshift generators", 2016): deterministic, dependency-free, so
    /// a failing seed reproduces exactly.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// The slots the sequences use: few enough that trees grow deep and
    /// slots get reused, and including the extreme proc and slot so a
    /// packing or loop-bound slip shows.
    const PROCS: [u8; 4] = [0, 1, 2, (MAX_PROCS - 1) as u8];
    const SLOTS: [u8; 8] = [0, 1, 2, 3, 4, 5, 254, 255];

    /// A random slot of the set that is occupied (`want_occupied`) or
    /// empty, or `None` if there is none.
    fn pick_where(rng: &mut Rng, w: &World, want_occupied: bool) -> Option<(u8, u8)> {
        let mut found = [(0u8, 0u8); PROCS.len() * SLOTS.len()];
        let mut n = 0;
        for &p in &PROCS {
            for &s in &SLOTS {
                if w.cs[p as usize].get(s).is_empty() != want_occupied {
                    found[n] = (p, s);
                    n += 1;
                }
            }
        }
        (n > 0).then(|| found[rng.below(n as u64) as usize])
    }

    fn pick(rng: &mut Rng) -> (u8, u8) {
        (
            PROCS[rng.below(PROCS.len() as u64) as usize],
            SLOTS[rng.below(SLOTS.len() as u64) as usize],
        )
    }

    struct World {
        cs: Box<[CSpace; MAX_PROCS]>,
        pools: Box<ObjectPools>,
    }

    impl World {
        fn new() -> Self {
            World {
                cs: Box::new([const { CSpace::new() }; MAX_PROCS]),
                pools: Box::new(ObjectPools::new()),
            }
        }
    }

    fn same(linked: &World, oracle: &World, seed: u64, step: usize) {
        for &p in &PROCS {
            for &s in &SLOTS {
                let (a, b) = (
                    linked.cs[p as usize].slots[s as usize],
                    oracle.cs[p as usize].slots[s as usize],
                );
                assert!(
                    a.parent == b.parent
                        && a.kind == b.kind
                        && a.pool_index == b.pool_index
                        && a.rights == b.rights,
                    "seed {seed} step {step}: slot ({p},{s}) differs: {a:?} vs {b:?}"
                );
                assert_eq!(
                    linked.cs[p as usize].generations[s as usize],
                    oracle.cs[p as usize].generations[s as usize],
                    "seed {seed} step {step}: generation of ({p},{s})"
                );
            }
            assert_eq!(
                linked.cs[p as usize].epoch, oracle.cs[p as usize].epoch,
                "seed {seed} step {step}: epoch of proc {p}"
            );
        }
        for i in 0..ENDPOINT_POOL_CAPACITY as u16 {
            assert_eq!(
                linked.pools.endpoints.get(i).map(|e| e.refcount),
                oracle.pools.endpoints.get(i).map(|e| e.refcount),
                "seed {seed} step {step}: endpoint {i}"
            );
        }
    }

    /// How often the sequences hit the shapes worth testing, so the
    /// test cannot pass by only exercising trivial trees.
    #[derive(Default)]
    struct Seen {
        deep_revokes: u32,
        cross_cspace_deletes: u32,
        root_deletes_with_children: u32,
        refused_inserts: u32,
        teardowns_reaching_other_cspaces: u32,
        recycles: u32,
    }

    fn occupied_count(w: &World) -> usize {
        PROCS
            .iter()
            .map(|&p| {
                SLOTS
                    .iter()
                    .filter(|&&s| !w.cs[p as usize].get(s).is_empty())
                    .count()
            })
            .sum()
    }

    /// The caps whose parent is `(p, s)`, and whether any is in another CSpace.
    fn children_of(w: &World, p: u8, s: u8) -> (usize, bool) {
        let id = w.cs[p as usize].cap_id(p, s);
        let mut n = 0;
        let mut cross = false;
        for &cp in &PROCS {
            for &cs in &SLOTS {
                if w.cs[cp as usize].get(cs).parent == id && !w.cs[cp as usize].get(cs).is_empty() {
                    n += 1;
                    cross |= cp != p;
                }
            }
        }
        (n, cross)
    }

    /// One random step, applied identically to both worlds.
    fn step(rng: &mut Rng, linked: &mut World, oracle: &mut World, seen: &mut Seen) {
        // Roll the operation first, then pick a slot it applies to, so
        // few steps are wasted and the trees grow deep.
        let roll = rng.below(100);
        let Some((p, s)) = pick_where(rng, linked, roll >= 15) else {
            return;
        };
        match roll {
            // A new root over a new endpoint.
            0..=14 => {
                let (Ok(a), Ok(b)) = (
                    linked.pools.endpoints.alloc(Endpoint::new()),
                    oracle.pools.endpoints.alloc(Endpoint::new()),
                ) else {
                    return;
                };
                assert_eq!(a, b);
                let cap = Cap {
                    badge: 0,
                    parent: CapId::ROOT,
                    pool_index: a,
                    kind: ObjectKind::Endpoint,
                    rights: CAP_RIGHT_READ | CAP_RIGHT_WRITE | CAP_RIGHT_GRANT,
                };
                revoke::insert(&mut linked.cs, p, s, cap).unwrap();
                insert(&mut oracle.cs, p, s, cap);
                inc_refcount(&mut linked.pools, ObjectKind::Endpoint, a);
                inc_refcount(&mut oracle.pools, ObjectKind::Endpoint, b);
            }
            // Mint (child) or copy (sibling, as `cap_copy` is today)
            // from (p, s) into a random empty target.
            15..=64 => {
                let (tp, ts) = pick(rng);
                let src = linked.cs[p as usize].slots[s as usize];
                let cap = if rng.below(4) == 0 {
                    src
                } else {
                    let id = linked.cs[p as usize].cap_id(p, s);
                    Cap::derive(&src, id, CAP_RIGHT_READ, 0).unwrap()
                };
                if !linked.cs[tp as usize].slots[ts as usize].is_empty() {
                    // The oracle refuses an occupied target too, by not
                    // placing anything: the linked side must refuse.
                    assert!(revoke::insert(&mut linked.cs, tp, ts, cap).is_err());
                    seen.refused_inserts += 1;
                    return;
                }
                revoke::insert(&mut linked.cs, tp, ts, cap).unwrap();
                insert(&mut oracle.cs, tp, ts, cap);
                inc_refcount(&mut linked.pools, cap.kind, cap.pool_index);
                inc_refcount(&mut oracle.pools, cap.kind, cap.pool_index);
            }
            65..=79 => {
                let (n, cross) = children_of(linked, p, s);
                seen.cross_cspace_deletes += u32::from(cross);
                let is_root = linked.cs[p as usize].get(s).parent.is_root();
                seen.root_deletes_with_children += u32::from(is_root && n > 0);
                revoke::delete(&mut linked.cs, &mut linked.pools, p, s).unwrap();
                delete(&mut oracle.cs, &mut oracle.pools, p, s);
            }
            80..=94 => {
                let before = occupied_count(linked);
                revoke::revoke(&mut linked.cs, &mut linked.pools, p, s).unwrap();
                revoke(&mut oracle.cs, &mut oracle.pools, p, s);
                seen.deep_revokes += u32::from(before - occupied_count(linked) >= 3);
            }
            // The process holding (p, s) dies.
            _ => {
                let own = SLOTS
                    .iter()
                    .filter(|&&s| !linked.cs[p as usize].get(s).is_empty())
                    .count();
                let before = occupied_count(linked);
                let generations = linked.cs[p as usize].generations;
                revoke::teardown(&mut linked.cs, &mut linked.pools, p).unwrap();
                teardown(&mut oracle.cs, &mut oracle.pools, p);
                assert!(linked.cs[p as usize].is_vacant());
                assert!((0..CSPACE_SLOTS)
                    .all(|i| linked.cs[p as usize].generations[i] >= generations[i]));
                seen.teardowns_reaching_other_cspaces +=
                    u32::from(before - occupied_count(linked) > own);
                // Half the time the proc id goes to a new process. The
                // oracle's version of that is spelled out here: a new
                // epoch and the generations back at 0.
                if rng.below(2) == 0 {
                    revoke::reset_isolated(&mut linked.cs, p).unwrap();
                    oracle.cs[p as usize].generations = [0; CSPACE_SLOTS];
                    oracle.cs[p as usize].epoch += 1;
                    seen.recycles += 1;
                }
            }
        }
    }

    /// ADR-006 acceptance 2: ≥ 10 000 random sequences give the same
    /// CSpaces through the links as through the scan.
    #[test]
    fn linked_tree_matches_the_scan_oracle_on_random_sequences() {
        const SEQUENCES: u64 = 10_000;
        const STEPS: usize = 32;
        // Full structural check after every step for the first
        // sequences, then once per sequence (it is O(all slots)).
        const CHECK_EVERY_STEP: u64 = 300;
        let mut seen = Seen::default();
        for seed in 1..=SEQUENCES {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let (mut linked, mut oracle) = (World::new(), World::new());
            for i in 0..STEPS {
                step(&mut rng, &mut linked, &mut oracle, &mut seen);
                same(&linked, &oracle, seed, i);
                if seed <= CHECK_EVERY_STEP {
                    if let Err(e) = tree::check(&linked.cs) {
                        panic!("seed {seed} step {i}: {e}");
                    }
                }
            }
            if let Err(e) = tree::check(&linked.cs) {
                panic!("seed {seed} end: {e}");
            }
        }
        // Each interesting shape must occur often, not just once.
        eprintln!(
            "deep revokes {}, cross-CSpace deletes {}, root deletes with children {}, refused inserts {}, teardowns reaching other CSpaces {}, recycles {}",
            seen.deep_revokes,
            seen.cross_cspace_deletes,
            seen.root_deletes_with_children,
            seen.refused_inserts,
            seen.teardowns_reaching_other_cspaces,
            seen.recycles
        );
        assert!(seen.recycles > 1_000, "recycles: {}", seen.recycles);
        assert!(
            seen.deep_revokes > 1_000,
            "deep revokes: {}",
            seen.deep_revokes
        );
        assert!(
            seen.cross_cspace_deletes > 1_000,
            "cross: {}",
            seen.cross_cspace_deletes
        );
        assert!(
            seen.root_deletes_with_children > 1_000,
            "root: {}",
            seen.root_deletes_with_children
        );
        assert!(
            seen.refused_inserts > 1_000,
            "refused: {}",
            seen.refused_inserts
        );
        assert!(
            seen.teardowns_reaching_other_cspaces > 1_000,
            "teardowns: {}",
            seen.teardowns_reaching_other_cspaces
        );
    }
}
