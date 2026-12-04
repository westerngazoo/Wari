# ADR-006 · The capability derivation tree keeps explicit links — revoke costs its subtree, never the whole system

**Status**: accepted by the architect 2026-12-02 (option A); binding
on the merge of this document. Implementation is one ticket (PM-110), sequenced
**ahead of** any growth of `MAX_PROCS` (dynamic module lifecycle,
Phase 2) and ahead of the Supervisor, whose authority rests on
`cap_revoke`.

Numbering note: ADR-003 is reserved for the wasmi upgrade and ADR-005
is the PGA/GAPU relationship (PM-97), so this is ADR-006.

## Context

A capability is derived from another by `cap_mint` / `cap_copy`, and
`cap_revoke` must remove a cap and **every** cap derived from it,
transitively — that is the only tool for withdrawing authority, and the
future Supervisor depends on it.

How the tree is stored today (`wari-cap`):

1. **Parent pointers only.** Each `Cap` (16 bytes, `#[repr(C)]`,
   `wari-cap/src/types.rs`) carries `parent: CapId`, a packed
   `generation << 16 | proc << 8 | slot`. Nothing records the children.
2. **Nodes live in fixed arrays.** `CSpace { slots: [Cap; 256],
   generations: [u16; 256] }`, one per process, `MAX_PROCS = 16`
   (`wari-cap/src/cspace.rs`); the kernel's copy is the static
   `CSPACES` in `kernel/src/cap/storage.rs`.
3. **Children are found by scanning.** `revoke` (`wari-cap/src/revoke.rs`)
   adds the target to a 4 096-bit set and then repeats full passes over
   all `MAX_PROCS × 256` slots, adding every cap whose parent is in the
   set, until a pass adds nothing. Since PM-88, `delete` also scans all
   slots once, to hand the deleted cap's children to its parent.

**Measured** (host, release build, `MAX_PROCS = 16`, 2026-12-02):

| Operation | Worst case a tenant can build | Host time |
|-|-|-|
| `revoke` | a chain of 254 caps minted into decreasing slots, so each pass meets one new link: 254 passes × 4 096 slots ≈ 1 M inspections | **1.06 ms** |
| `delete` (with PM-88 re-parenting) | one pass over 4 096 slots | 2.9 µs |

On the VF2's U74 (in-order, dual-issue, ~1.5 GHz) this is estimated at
10–20 ms for one `revoke` — **with interrupts masked** (INV-1: cap
syscalls run to completion in S-mode). The estimate is to be replaced
by a silicon measurement (see Acceptance).

The cost is `O(depth × MAX_PROCS × 256)`, set by the size of the whole
system rather than by the work the caller created. The plan is
thousands of instances per board: at `MAX_PROCS = 1024` the same chain
costs over a second of frozen machine, and any tenant can trigger it
with its own caps. That is a denial of service on every other tenant,
and a latency floor no real-time workload survives.

## Options considered

### A. Explicit parent / first-child / sibling links (recommended)

A parallel array in each `CSpace` — `links: [Link; 256]`, next to
`generations` — with `parent`, `first_child`, `next_sibling`,
`prev_sibling`, each a packed `(proc, slot)` or `NONE`. `Cap` keeps its
16-byte layout.

| Operation | Cost |
|-|-|
| `mint` / `copy` | O(1): push the new cap at the head of the parent's child list |
| `delete` | O(children): re-point each child at the grandparent and splice the child list into the grandparent's |
| `revoke` | O(subtree): depth-first walk over the links with no stack (descend to `first_child`, else `next_sibling`, else climb `parent` until a sibling exists or the root is reached), clearing on the way back up |

No global scan remains. A `revoke` costs exactly the caps its caller
derived. Children are known directly, which keeps the invariants simple
enough to prove with Kani (acyclic; `x.first_child.parent == x`; sibling
lists doubly linked and consistent; `revoke(x)` empties exactly the
subtree of `x`).

Memory: 4 links × 2 bytes (or 4 bytes once `MAX_PROCS > 256`) × 256
slots = 2–4 KiB per process, on top of today's ~4.6 KiB.

### B. seL4's mapping database: a doubly linked list in depth-first order

seL4 keeps one list of all capabilities in pre-order; a cap's subtree
is the run of entries after it that are "below" it. `cteInsert` links a
child right after its parent; `cteDelete` unlinks a node, which leaves
its children in place under the grandparent; `Revoke` walks forward
while entries are descendants. Same asymptotic costs as A.

Not recommended for Wari: seL4 decides "is a descendant of" with
per-object-type rules (`isMDBParentOf`, badges, the `revocable` bit)
rather than a stored depth or parent. Reproducing that predicate for
Wari's kinds is more code to verify than A's explicit parent field,
and a stored depth would turn `delete` into O(subtree) (every
descendant's depth changes).

### C. Keep the scan, bound the damage

Cap derivation depth (e.g. 8) and per-revoke work, or make revoke
preemptible. Lowers the worst case but keeps it proportional to
`MAX_PROCS`, and preemptible revoke adds partially-revoked states that
every other cap syscall must then handle. Rejected as the end state;
usable as a stop-gap only if A slips past the growth of `MAX_PROCS`.

### D. Do nothing until `MAX_PROCS` grows

Today's 1 ms host / ~10–20 ms silicon worst case is tolerable for the
baked tenants. Rejected: the dynamic module lifecycle grows
`MAX_PROCS` by construction, and the Supervisor and per-tenant
revocation are designed on top of `revoke` — changing the tree after
them means re-verifying both.

## Decision

**Option A**: explicit parent / first-child / sibling links in a
parallel per-CSpace array, maintained only by `wari-cap`'s mint, copy,
delete and revoke; stackless depth-first revoke over the links; the
scan-based implementation kept as the test oracle. Chosen by the
architect on 2026-12-02.

## Derivation semantics fixed in the same change

Reviewing PM-88 found two places where authority escapes the tree.
Both are fixed together with the new layout, because they change who
is whose parent and the layout is being rewritten anyway.

1. **`cap_copy` makes a child of the source, not a sibling.** Today a
   copy takes the source's parent, so copying a *root* creates a second
   root that no revoke reaches. A holder that expects its grant to be
   revoked can copy it first and keep the copy: the same revocation
   bypass as PM-88, by one call. seL4 treats `Copy` like `Mint`: the new
   cap is derived from the source and `Revoke` on the source removes it.
   Rights stay equal (INV-10 holds), and deleting the source hands the
   copy to the source's parent (PM-88), so nothing is lost.
2. **A tenant's Net cap is derived, per tenant, from a kernel-held
   network authority.** Today `install_tier1_net_cap` installs every
   tenant's Net cap as a root, although its comment says it is derived
   from the driver's. Security first: the parent must be an authority
   that only the kernel (and later the Supervisor) holds, not the
   driver — a provider should not be able to revoke its clients'
   rights, and least authority keeps that power where policy lives.
   The kernel keeps one root Net cap in its own CSpace and mints one
   **badged** child per tenant (badge = proc id). Revoking that child
   removes the tenant's network at once, sockets included, through the
   existing Net → Socket derivation (INV-26). Performance second: with
   the explicit links that revoke costs the tenant's own subtree; the
   badge gives the per-tenant identity for socket quotas and
   accounting in O(1), with no lookup.

Dynamic modules granted Net by the Supervisor (`runtime/modreg.rs`)
get theirs the same way.

## Consequences

- `wari-cap` gains `links` in `CSpace` and keeps `generations` for
  anti-ABA on externally held `CapId`s (INV-17); derivation no longer
  depends on generations matching.
- `mint`, `copy`, `delete`, `revoke` and tenant teardown maintain the
  links; nothing else may write them (a new INV-N, "the derivation
  links are written only by `wari_cap::revoke`/`mint`", with a Kani
  harness).
- PM-88's re-parenting becomes the O(children) splice.
- The current scan-based `revoke` stays in the test tree as the oracle
  for property tests (random mint/copy/delete/revoke sequences must give
  identical CSpaces).
- Kernel call sites (`kernel/src/cap/syscall.rs`, `cap/revoke.rs`) keep
  their signatures; the change is inside `wari-cap`.

## Implementation notes

The links landed in three steps, each one reviewable on its own.

**Step 1: the links.** What it adds:
- `wari_cap::tree` holds one `Link { first_child, next, prev }` per slot. Each link is a 16-bit `(proc, slot)`, so a CSpace grows by 1.5 KiB, or 24 KiB across 16 procs.
- `wari_cap::revoke::insert` is new. `delete` and `revoke` are rewritten over the links.
- The scan moves to `wari_cap::oracle`, compiled only for tests.
- `CSpace` fields become private to the crate, so the compiler now enforces INV-33's "written only by `wari-cap`".


Where step 1 departs from the text above:
- **Three links, not four.** The parent stays in `Cap::parent`, where it already was, with its generation.
- **Acceptance 4 measures at 64 and 255, not 256.** The 16-bit packing caps `MAX_PROCS` at 255, enforced at compile time.
- **Some kernel call sites change.** The syscall signatures are unchanged, but the kernel now installs caps through `insert` and `insert_root`, so the boot helpers return `Result`.
- **The proc-id reset is guarded.** It goes through `wari_cap::revoke::reset_isolated`, which refuses to reset a CSpace that is linked to another one.

**Step 2: the semantics.**
- `cap_copy` derives a child of its source, with the source's rights and badge.
- The kernel's CSpace (proc 0, which never runs) holds the root of every boot-time object: the UART and exit endpoints, Net, the demo IPC endpoint, the NIC notification and the EventLog. One helper, `cap::boot::grant`, derives every module cap from those roots, links it in the tree and counts its reference.
- The badge is the tenant's proc id on Net. A badged cap cannot be re-badged (INV-15).
- This step goes further than the decision text above, which named only Net:
  - The stdout, exit, demo IPC, notification and EventLog caps are derived the same way, by the architect's decision of 2026-12-03.
  - The grant path now counts every reference. The old manual refcount arithmetic skipped the caps of dynamic tenants, so a few `cap_delete`s could free a shared endpoint that other tenants still used.
- One `MAX_PROCS`: `wari-validate` re-exports the one in `wari-cap`, replacing its own 64.
- Tenant teardown by revoke stays separate work; INV-33 records why nothing reuses a proc id today.

**Step 3: the measurement.** The VF2 bench.

## Acceptance

1. Kani harnesses for the tree invariants listed under option A.
2. Property tests against the scan oracle (≥ 10 000 random sequences).
3. Worst-case `revoke` and `delete` measured on the VF2 with the
   `bench` profile, recorded here, and a documented bound.
4. The same benchmark at `MAX_PROCS = 64` and `256` (host) shows the
   cost does not grow with `MAX_PROCS`.

## Prior art

- seL4 mapping database: `cteInsert`, `cteDelete`, `cteRevoke`
  (Klein et al., *seL4: Formal Verification of an OS Kernel*, SOSP '09;
  the MDB invariants are part of the abstract specification).
- KeyKOS / EROS capability trees (Shapiro et al.).
- Fiasco.OC mapping tree for revocation of delegated rights.
- Intrusive child/sibling trees with stackless traversal: the classic
  "left-child right-sibling" representation (Knuth, TAOCP vol. 1,
  §2.3.2).
