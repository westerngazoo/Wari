# Wari — Invariants (INV-N catalog)

> This document is the **source of truth** for what makes Wari's unsafe
> code sound. Every `unsafe` block in the kernel carries a
> `// SAFETY: INV-N` comment citing an invariant below. When an
> invariant is violated (e.g., SMP lands and INV-1 changes), every
> citing site needs revisiting.

Format inherited from `../goose-os/docs/unsafe-audit.md`.

---

## Loaded-bearing invariants (Phase 0 baseline)

### INV-1 · Single-Hart Kernel

> Only one hart executes kernel code at a time. Interrupts are disabled
> on entry to the trap vector and not re-enabled until sret back to
> userspace.

**Consequence**: `static mut` access without synchronization is sound
for scheduler-owned state (`PROCS`, `CURRENT_PID`, `TICKS`, etc.).

**Amendment (build 155) — this invariant now does real work.** From
Phase 0 through build 154, `sstatus.SIE` was never set anywhere in the
kernel. `sie.SEIE` was set in `plic::init`, so the *cause* was enabled,
but *delivery* was globally masked: no asynchronous S-mode interrupt
was ever taken. Every `static mut` above was protected not by INV-1 but
by something far stronger and entirely accidental — the total
impossibility of preemption. `trap.rs`'s `SCAUSE_S_EXT` arm and
`plic::dispatch` had never once executed.

Build 155 sets `sstatus.SIE` as the last boot step so the console UART
IRQ can reach the kernel. From that instruction onward the kernel is
genuinely preemptible and INV-1 is load-bearing. Two rules follow, and
a new handler that breaks either is a soundness bug, not a style
issue:

1. Per **R2**, an interrupt handler allocates nothing. The bump
   allocator's `HEAP_CURSOR` and the small-block pool's index are
   `static mut` with no reentrancy guard; an allocating handler that
   preempts `alloc()` corrupts them.
2. A handler must not touch capability or scheduler state.
   `cap::object_pools()` is a *safe* function returning
   `&'static mut`; a handler calling it while ordinary kernel code
   holds the same reference creates two live `&mut` — aliasing UB
   independent of hart count. The UART path in `plic::dispatch`
   therefore reads the UART and nothing else.

**Known exposure**: the IRQ→Notification path in `plic::dispatch` *does*
call `object_pools()`. It is unreachable on `vf2` (no IRQ is bound
there) and reachable on `qemu` only via the VirtIO-net IRQ. Making that
path re-entrancy-safe is required before any second bound IRQ.

**When this breaks**: SMP. Every INV-1 citation needs per-hart or
locked access.

### INV-2 · Trap Frame Exclusivity

> While a trap handler runs, the current hart owns the `TrapFrame`
> it was handed. No other code path touches it until sret (or, for a
> U-mode process that ends, until the leave path returns from
> `__umode_enter`).
>
> `sscratch` tells the trap entry which mode trapped: it is **0 while
> the kernel runs** and **the kernel stack pointer while U-mode runs**.
> `trap::install` zeroes it before the first trap can arrive; only
> `__umode_enter` and the U-mode resume path in `trap.S` set it
> non-zero, immediately before `sret` to U-mode, and the U-mode entry
> path zeroes it again before calling Rust.

**Consequence**: `&mut TrapFrame` parameters in trap handlers do not
alias, and a trap from U-mode always lands on a kernel stack — never
on the stack pointer U-mode left behind (ADR-004 step 1).

**When this breaks**: nested interrupts (reentrant traps), prevented
by SIE=0 during trap service; or a non-zero `sscratch` while the kernel
runs, which would make an S-mode trap switch to a stale stack. Tested
by `tests/security/tests/umode_kernel_read.rs`, which exercises both
modes on every boot.

### INV-3 · MMIO Address Validity

> Hardcoded MMIO bases are fixed by hardware spec. Writes/reads to
> these addresses are hardware register operations, not arbitrary
> memory access.

**Consequence**: `VolatilePtr`/`VolatileRef` wrapping of fixed MMIO
addresses is sound.

**When this breaks**: porting to a different SoC layout. MMIO bases
move behind `platform::` module.

### INV-4 · Linker Symbol Addresses Are Valid

> Linker script exports symbols (`_end`, `_heap_end`, etc.) whose
> addresses are bound at link time. Taking `&X as *const u8 as usize`
> yields that address.

**Consequence**: reading linker symbol addresses is sound; no deref.

**When this breaks**: linker script renames or symbol-stripping builds.
CI asserts the symbols exist in the final binary.

### INV-5 · Page Allocator Returns Kernel-Writable PAs

> `BitmapAllocator::alloc()` returns a PA in the range `[_end,
> _heap_end)`. The kernel identity-maps this entire range RW.

**Consequence**: writes through allocator-returned PAs don't clobber
kernel text.

### INV-6 · Page-Table Walker Returns Installed PAs

> `page_table::walk(root, va, cb)` invokes the callback only when VA
> resolves to a present leaf PTE whose PA was installed via validated
> mapping.

**Consequence**: callbacks receive PAs owned by the caller's process.

### INV-7 · Privileged ASM Is Privileged

> Inline assembly touching CSRs, `sret`, `ecall`, `wfi`, `sfence.vma`
> is sound because the kernel executes in S-mode.

**Consequence**: unsafe-block reason is "Rust requires `unsafe` around
asm"; the instruction itself is permitted at this privilege level.

### INV-8 · Static-Mut Singleton Accessors Are Called Post-Init

> `page_alloc::get()`, `runtime::get()`, driver accessors return
> `&'static mut` to statics initialized once in boot. Callers obtain
> these references only after the corresponding `init()` has run.

**Consequence**: returned references are to initialized state.

### INV-9 · Bytewise Struct Reinterpretation Is Bounds-Checked

> Reinterpreting `&[u8]` as a `&StructT` is preceded by a length check
> (`slice.len() >= size_of::<StructT>()`) AND alignment verification
> (or `read_unaligned`).

**Consequence**: struct reads don't extend past the slice, don't cause
unaligned access faults.

**Open**: goose-os followed this for length but not alignment — see
`../goose-os/docs/unsafe-audit.md` follow-up #1. Wari cherry-picks
with the alignment fix.

### INV-12 · Kernel Heap: Boot-Only Bump Arena Plus a Fixed Small-Block Pool

> The kernel heap (`runtime/heap.rs`) has two parts.
>
> 1. **Bump arena.** `[HEAP_CURSOR, HEAP_END)` is initialized exactly
>    once during `kvm::init()` and never re-initialized. After init it
>    is mutated only by `alloc()`, `HEAP_CURSOR <= HEAP_END` always
>    holds, and freeing a bump range is a no-op (arena-per-boot).
> 2. **Small-block pool** (PM-115). Every request of at most 128 bytes
>    and alignment is served from a static pool of 128-byte blocks
>    reserved at link time (`SMALL_MEM`), and only from it. A block is
>    handed out only while free and returns to the pool when freed. A
>    full pool fails the request; it never falls back to the bump, so
>    a request that is freed never leaks.
>
> A host fn that is about to block a tenant first checks
> `heap::room_to_suspend()` and answers `E_NOMEM` when the pool lacks
> the two blocks a suspension takes. A tenant therefore cannot drive
> the kernel into an allocation failure by blocking.

**Consequence**: the allocator's `unsafe` blocks rely on INV-1 (single-
hart) for exclusive access to the cursor and the pool index, and on the
post-init guarantee that `HEAP_CURSOR <= HEAP_END`.

**How R2 reads against this**: wasmi 0.32.3 boxes a host error every
time a host fn suspends a tenant (two 88-byte boxes, one freed at once,
the other on resume). Those boxes come out of the pool, which is the
pre-allocated static slab R2 allows. Their number is bounded (one live
box per blocked tenant plus one transient), and they are freed on
resume. R2 is read as "no allocation from the bump arena and no
unbounded allocation in dispatch or host-fn context". R2 is not
rewritten.

**The pool is a hard cap on every small object wasmi allocates**, not
only on suspension boxes: a host error of any kind (including
`proc_exit` and traps) and the small allocations of module
instantiation come out of it too. After a full boot it holds 279 of
4 096 blocks (measured on QEMU, constant across 120 000 IPC blocks),
and a tenant retains at most one block while blocked. A small request
that finds the pool full prints `[heap] small-block pool full` before
the caller's allocation-failure path stops the kernel. Only the
suspension paths are guarded today; whether unguarded small requests
should fall back to the bump arena is an open decision, and the cap
must be revisited before modules are uploaded over the network.

**Enforcement**: the boot self-test `heap::self_test` (with one block
left a suspension is refused, with two it is accepted),
`wari_mem::small_slab` host tests (bookkeeping),
`tests/security/tests/wasmi_block_alloc.rs` (pins wasmi's two 88-byte
boxes per block), and `tests/security/tests/ipc_block_no_leak.rs`
(more than 120 000 blocks at boot with a flat heap cursor). Before
PM-115 the kernel stopped after about 9 400 blocks.

**When this breaks**: Phase 1's real allocator lands. INV-12 retires; a
new INV covers the replacement allocator's invariants (free-list
integrity, etc.).

---

## Phase-1b invariants (capability system)

These invariants govern the dynamic capability system introduced in
Phase 1b (cap-primitive PR 1, kernel-objects PR 2, syscall-surface
PR 3). Architectural contract in `docs/cap-system-design.md`.

### INV-10 · Capability Monotonicity *(Phase 1b)*

> For any successful `Cap::derive` invocation that produces a child
> cap from a parent, `child.rights & !parent.rights == 0`. The
> kernel never produces a child cap with rights its parent does not
> hold.

**Consequence**: rights cannot be silently amplified through a chain
of mints. The audit story for Phase 4: a static analysis of every
mint site verifies the `requested & !parent.rights == 0` check.

**Enforcement**: `kernel/src/cap/types.rs::Cap::derive` rejects
violations with `KernelError::PermissionDenied`. Property-checked by
`cap::proofs::derive_preserves_rights_monotonicity` and
`derive_rejects_rights_amplification` (PR 1).

**When this breaks**: never legitimately. Any code path that
constructs a `Cap` value without going through the rights check is a
soundness bug.

### INV-11 · Tier-2 Grants Are Signed *(Phase 1b)*

> A Tier-2 module's CSpace is populated only from caps declared in
> its signed manifest (the existing `runtime::sign::verify` gate at
> the binary level extends to the cap manifest in Phase 1b PR 2).
> Tier-1 modules are similarly populated from compiled-in manifests
> in Phase 1b; Phase 2+ moves Tier-1 manifests to signed
> distribution.

**Consequence**: every cap reachable by a Tier-2 instance traces
back, via parent-chain or IPC delegation, to a kernel-issued root
cap that was authorized by signature.

**Enforcement**: PR 2's boot-time root-cap construction is the only
producer of root caps and consults the signed manifest as input.

**Amendment (Phase 2, dynamic loading)**: the "Phase 2+ moves Tier-1
manifests to signed distribution" clause above is now partially due.
A Tier-1 module arriving at RUNTIME (`runtime::modreg`) must be a
signed envelope: `sign-module` refuses to sign a binary without an
embedded manifest whose declared import/export surface exactly matches
the binary (both directions), and the kernel verifies the ed25519
envelope before any byte is treated as a module. Manifest ABI v2
(`DriverKind::Tier1App`). A dynamic tenant's CSpace gets the minimal
set (stdout + exit) regardless of manifest contents — wider authority
is a Supervisor grant, never a default. Baked demo tenants remain
compiled-in manifests until they migrate.

### INV-15 · Capability Forgery Prevention *(Phase 1b)*

> No userspace code path produces a `Cap` value that the kernel did
> not construct. The `Cap` type's only public constructors are
> `Cap::empty()` (for unused slots) and `Cap::derive()` (which
> requires a parent and goes through the rights check). Userspace
> WASM cannot construct a `Cap` value at all — it manipulates
> capabilities only via syscall slot indices.

**Consequence**: a Tier-1 or Tier-2 WASM module passing untrusted
bytes to a syscall cannot smuggle a synthetic cap; the kernel only
ever reads cap data from its own static memory, indexed by syscall
arguments that are themselves bounds-checked.

**Badges** (ADR-006 step 2). A badge is the identity the kernel stamps
on a grant: the tenant's proc id on its Net cap and on its demo IPC
Endpoint cap. Only Endpoint and Net caps carry one. `Cap::derive` gives
a child of a **badged** parent the parent's badge and ignores the
requested one, so a tenant cannot mint a cap that claims another
tenant's identity from a badged cap. A child of an **unbadged** parent
takes the badge it asks for, as in seL4, so the holder of an unbadged
Endpoint cap can choose any badge for that endpoint. This is seL4's rule that
a badged capability cannot be re-badged. Host tests:
`derive_of_a_badged_parent_keeps_its_badge` and
`derive_net_carries_badge`. Kani: `derive_never_rebadges`, verified
(Kani 0.68), and a mutation of the badge rule makes it fail. On QEMU, `apps/sockleak` checks that its Net badge is its proc
id and that a child minted with another badge keeps it
(`socket_cap_lifetime.rs`, `SOCKLEAK_BADGE_OK` in both probes).

**IPC delivery** (PM-114). The badge an IPC receiver sees is the badge
of the Endpoint cap the sender invoked, never bytes the sender wrote:
on send, call and reply `kernel/src/ipc.rs` passes the message through
`MsgRegs::sealed(cap_badge)` before it is stashed or delivered, so the
badge field of the wire format is kernel-written. This is seL4's
badged-endpoint delivery; the one departure is that a reply also
carries a badge (the replier's cap), because replies here go through
an Endpoint cap rather than a one-shot reply cap.

*Precondition.* The badge names the sender only on an endpoint where
every cap a tenant holds is badged: an unbadged cap lets its holder
mint a child with any badge (see above). The demo IPC endpoint meets
it. The stdout (`uart_ipc_ep`) and exit (`kernel_exit_ep`) Endpoint
caps every Tier-1 tenant holds are still unbadged; nobody receives on
those endpoints today, so no receiver can be misled, but badging them
is open work.

Host tests:
`sealed_replaces_a_forged_badge_with_the_cap_badge` and
`sealed_by_an_unbadged_cap_delivers_zero_whatever_the_sender_wrote`.
On QEMU, both `apps/hello` instances write a bogus badge on every
message and check that the peer's proc id arrives instead, both ways
(`ipc_badge_forgery.rs`).

**Enforcement**: Rust privacy + an internal-use convention that
never adds a public all-fields constructor. Property-checked by
`cap::proofs::derive_rejects_reserved_rights_bits` (PR 1) and the
Phase 1b PR 3 syscall trampoline tests.

**When this breaks**: a `mem::transmute<[u8; 16], Cap>` or
equivalent slipping past review. Caught by the `unsafe` audit — every
`transmute` requires INV-N citation.

### INV-16 · Derivation Chain Integrity *(Phase 1b)*

> For every successful derivation, the child cap has the same
> `kind` and `pool_index` as its parent. The mint operation never
> retargets the underlying kernel object.
>
> Equivalently, after `child = Cap::derive(parent, parent_id, r,
> b).unwrap()`, both `child.kind == parent.kind` and
> `child.pool_index == parent.pool_index` hold.

**Consequence**: revocation is sound. A depth-first walk from any
cap following `parent`-equality finds every descendant; no
descendant can escape revocation by claiming a different kernel
object than its ancestor.

**Enforcement**: `Cap::derive` (PR 1) copies `kind` and `pool_index`
from the parent without modification. Property-checked by
`cap::proofs::derive_preserves_kind_and_pool_index` and
`derive_records_parent_id` (PR 1).

**When this breaks**: SMP, where a mint and a revoke could race on
the same parent slot. INV-1 covers Phase 1b's single-hart
guarantee; the Phase 2+ SMP migration revisits this invariant.

### INV-17 · Generation-Counter Anti-ABA *(Phase 1b)*

> Every CSpace slot has a 16-bit generation counter that, for as
> long as the CSpace has the same owner, monotonically increases on
> each transition occupied → empty → occupied. A child cap's `parent` field names its parent by slot
> *and* generation, so a cap later minted into the same slot (at
> generation `N+1`) is never mistaken for the parent of a child that
> named generation `N`: its revoke does not sweep that child.
>
> Every CSpace also has an **epoch**: the number of processes that
> owned it before the current one. A `CapId` carries it next to the
> slot and the generation (`epoch:32 | generation:16 | proc:8 |
> slot:8`), so a reference taken under one owner of a proc id never
> matches a cap of the next owner, even at the same slot and the same
> generation. That is what allows the generations to start at 0 again
> for each owner.
>
> Deleting a cap does **not** leave its children pointing at the
> bumped slot: `wari_cap::revoke::delete` first hands them to the
> deleted cap's own parent (`CapId::ROOT` if it was a root), so a
> revoke of any ancestor still reaches every descendant (PM-88).
> Before PM-88 this text claimed the revocation walk "detects the
> mismatch and clears the orphan"; it never did — an orphan was
> simply out of every ancestor's reach.

**Prior art**: seL4's mapping database (MDB). `cteDelete` unlinks a
node from the depth-ordered derivation list, so its children stay
below the grandparent and `Revoke` on any ancestor still reaches
them. Since ADR-006 Wari keeps the tree with explicit first-child /
sibling links (INV-33) and gets the same guarantee by splicing the
children into the parent's list on delete.

**Consequence**: a cap's parent reference is valid only as long as
the slot it points to retains the same generation. ABA attacks
(slot freed, refilled with an unrelated cap, child claims to be
derived from the new occupant) are structurally impossible.

**Enforcement**: every slot that empties bumps its generation with
`saturating_add`, in one place — `remove` in `wari_cap::revoke`, which
both `delete` (single cap: `cap_delete`, and the Socket-cap drop of
`net_socket_close` and tenant teardown) and `revoke` (the cascade) go
through. `delete` hands the children up before it bumps. The
comparison is in `wari_cap::revoke::insert`: a parent reference must
equal `CSpace::cap_id` of the slot it names — current generation and
current epoch — so a stale `CapId` never becomes a parent and no orphan
is ever placed. The epoch is raised in one place,
`wari_cap::revoke::reset_isolated`, which is the only way a CSpace goes
to a new owner. Prior art for the epoch: the per-object version number
an EROS capability carries, which KeyKOS calls the allocation count
(Shapiro, Smith and Farber, "EROS: a fast capability system",
SOSP '99). Host tests
in `wari_cap::revoke::tests`:
`pm88_revoke_reaches_the_child_of_a_deleted_cap` (the defect),
`delete_hands_children_to_the_grandparent`,
`delete_keeps_a_deep_chain_reachable`,
`deleting_a_root_makes_its_children_roots`,
`a_reused_slot_does_not_inherit_the_old_children` (the new occupant's
revoke takes its own child and nothing else), and
`insert_refuses_a_stale_or_dangling_parent_reference`,
`a_reference_from_the_previous_owner_never_matches_the_next` (same
slot, same generation, different epoch) and
`a_slot_retired_by_one_owner_is_usable_by_the_next`; Kani:
`delete_hands_the_children_to_the_grandparent` and `capid_round_trips`.

**When this breaks**: a single slot is re-occupied 65,535 times in
one boot. The counter then saturates at `GENERATION_RETIRED`
(`u16::MAX`) and the slot is **retired**: `insert` and
`CSpace::insert_root` refuse it and `find_empty` skips it, so within
one epoch no two occupants of a slot ever carry the same generation and
a cached handle that records one (the registered ring handles,
`kernel/src/cap/ring_drain.rs`) cannot match a later cap of the same
owner. The cost is
one slot of one CSpace, lost to the tenant that saturated it and only
to that tenant: `reset_isolated` gives the next owner of the proc id
every slot back, under a new epoch. So a tenant cannot make its proc
id unusable by retiring a *boot-granted* slot (65 535 mint/delete
cycles on it). Host tests:
`a_retired_slot_takes_no_cap_and_is_skipped` (`wari_cap::cspace`) and
`insert_refuses_a_retired_slot` (`wari_cap::revoke`).

The epoch saturates too, at `EPOCH_RETIRED` (2^24 − 1; 24 bits because
the same counter is meant for IPC badges, next to the 8-bit proc id).
`reset_isolated` then refuses, so that CSpace never gets another
owner. Host test: `reset_isolated_refuses_a_retired_epoch`.

Still open, for the process-exit teardown in the kernel:
- `wari_cap::revoke::teardown` empties a dead process's CSpace (host
  tests `teardown_*` and the teardown and recycle steps of the property
  test against the scan oracle; no Kani harness, see
  `wari-cap/src/proofs.rs`). The kernel does not call it yet.
- The registered ring handles (`kernel/src/cap/ring_drain.rs`) record
  the slot generation only, not the epoch. With the generations back
  at 0 for each owner, a handle left in a reused proc id's table could
  match the new owner's cap. The teardown must clear that table, or
  the handle must record the epoch.
- `modreg::alloc_proc_id` does not look at the epoch. Once proc ids
  are reused it must skip one whose CSpace is retired, or every spawn
  that lands on it fails in `install_tier1_grants`. `reset_isolated`
  reports a retired epoch and a still-linked CSpace with the same
  error today; the allocator will need to tell them apart.

### INV-18 · CSpace Slot Index Bounds *(Phase 1b)*

> Every kernel access to a CSpace slot bounds-checks `slot <
> CSPACE_SLOTS` before indexing. The two access paths
> (`CSpace::lookup` and `CSpace::get`) take a `u8`; `lookup` returns `None` for
> out-of-bounds; syscall trampolines map `None` to
> `KernelError::InvalidArgument`.

**Consequence**: `CSpace::slots[i]` is always sound (`i < 256`).
No raw `slots[]` indexing exists outside `wari-cap`.

**Enforcement**: slot indices are `u8` and `CSPACE_SLOTS` is 256, so
every index is in range by type. Since ADR-006 the slot array is
private to `wari-cap` (INV-33); the kernel reads a slot with
`CSpace::get(slot: u8)`. Host tests: `cspace::tests::lookup_*`.

**When this breaks**: `CSPACE_SLOTS` ever increases past 256. Then
the slot-index type widens past `u8`; ABI-breaking change requiring
a versioned syscall set.

### INV-19 · Tier-Shape Compatibility *(Phase 1b reserved)*

> A Tier-1 process cannot hold a cap to a kernel-object kind that
> is Tier-2-only. Phase 1b ships no Tier-2-only kinds (Endpoint,
> Notification, Untyped, Frame are all kind-agnostic from a cap
> perspective; Tier-2-ness applies to module loading, not to cap
> objects). Reserved against Phase 2+ when Tier-2-only kinds appear
> (`IrqHandler`, `MmioWindow`, etc.).

**Consequence**: a Tier-1 module cannot, today or in the future,
acquire a cap whose mint path is gated on "caller is Tier-2".

**Enforcement**: per-kind mint paths inspect the caller's tier and
refuse if the kind is incompatible. Phase 1b's mint path is
uniform across the four kinds; the check is structurally a no-op
today, shaped to grow.

**When this breaks**: an attacker minting a Tier-2-only kind from a
Tier-1 process. Caught structurally.

### INV-23 · IRQ Routing Determinism *(Phase 1b PR Net-1)*

> The PLIC dispatcher reads the static array
> `IRQ_NOTIFICATION_BINDINGS: [Option<u16>; MAX_BOUND_IRQS]` to map
> a hardware IRQ source to the kernel `Notification` pool index it
> should signal. Phase 1b binds at boot only (via
> `mmio::plic::bind_irq_to_notification`); after the kernel finishes
> initialization, no path mutates the bindings. The trap handler's
> claim → signal-notification → complete cycle is therefore
> deterministic and read-only after init.

**Consequence**: a reader of the trap path can verify "every IRQ
that fires routes to one specific notification, the same way every
time" by inspecting the static binding table. No race, no dynamic
re-binding mid-flight.

**Enforcement**: `IRQ_NOTIFICATION_BINDINGS` is `static mut` but
the only writer is `bind_irq_to_notification`, called exclusively
from boot-time setup paths (`cap::boot::init_root_caps` extends to
this in PR Net-3). The trap handler's `dispatch()` only reads.

**When this breaks**: Phase 1c when a `sys_irq_bind` syscall lands
to allow drivers to register IRQs at runtime. INV-23 is then
replaced by INV-1 (single-hart) covering the binding write path.

### INV-20 · NIC MMIO Window Validity *(Phase 1b PR Net-1)*

> Every `net_mmio_read32` / `net_mmio_write32` validates its address
> against `wari_validate::is_net_mmio_addr` for the active platform
> before the access. Sister invariant to INV-3, which covers the
> fixed-base UART and PLIC windows; this one covers a window that is
> per-platform data rather than a single hardcoded base.

**Consequence**: a Tier-2 driver cannot reach an MMIO address outside
its licensed NIC window, even though it supplies the address itself.

**Enforcement**: `kernel/src/runtime/host_fns.rs` checks
`validate::is_net_mmio_addr(addr)` and returns `E_INVAL` before the
`write_volatile`/`read_volatile`. The window table lives in
`wari-validate` as data (`windows::qemu::NET_WINDOWS`,
`windows::vf2::NET_WINDOWS`) and is host-tested.

**Known gaps** — recorded rather than implied, because this invariant
was cited by three `unsafe` blocks for months while existing only as a
row in `docs/net-driver-design.md`:

1. `is_net_mmio_addr` tests a **single byte**, and the caller then
   performs a **4-byte** access. An address 1–3 bytes below a window's
   end passes validation and touches up to 3 bytes past it. The check
   should be `addr + 4 <= window_end`.
2. Nothing verifies 32-bit alignment. The SAFETY comment at
   `host_fns.rs` asserts "the driver presents 32-bit-aligned offsets" —
   an assumption about caller trust written into a soundness proof,
   with no check behind it.
3. The address is validated; the **value** is not. The DMA
   descriptor-base registers sit inside the licensed window, so a
   Tier-2 driver can point the engine at arbitrary physical memory.
   See the Tier-2 confinement note in `docs/security-model.md` — this
   is a threat-model decision, not a bug this invariant can fix.

**When this breaks**: a third platform. The window table gains an arm;
missing it means the driver's MMIO is rejected outright, which is the
correct loud failure.

### INV-21 · Socket Cap Implies Net Cap Existence *(Phase 1b PR Net-1)*

> Every `Socket` cap's `net_idx` references a live `Net` pool entry.
> Revoking a `Net` cap cascades to every `Socket` minted from it.

**Enforcement**: the INV-16 derivation chain — a Socket is always
derived from the Net cap it names, so the existing revocation cascade
covers it. No separate mechanism.

### INV-22 · NIC Initialization Is Boot-Once *(Phase 1b PR Net-1)*

> The Tier-2 net driver's NIC-init path runs exactly once per boot,
> triggered by the driver's `_start`. Every later Tier-1 socket call
> assumes an initialized NIC.

**Consequence**: socket host functions may treat the NIC as ready
without re-checking, and the driver's `static mut` device state has a
single writer at a known point in boot (INV-14).

**When this breaks**: driver restart or hot-reload. Neither exists in
Phase 1; both would need an explicit re-init path and a way to quiesce
in-flight DMA first.

### Design-level invariants not yet in this catalog

`INV-α` (a registered handle names a cap the kernel already proved),
`INV-β` (every SQE is copied out of linear memory before use), and
`INV-γ` (generation re-check on each drain) are cited in prose in
`kernel/src/cap/ring_drain.rs` and specified in
`docs/cap-registered-fastpath-design.md` §5. **No `unsafe` block cites
them**, so they are not R1 violations — but they should take real
numbers when the registered-fastpath work lands rather than staying
Greek.

### INV-25 · DMA Descriptor Ownership *(Phase 1c)* — **enforced on both NICs (GMAC: silicon run pending), see Status**

> Once software sets the OWN bit on a descriptor, it does not read or
> write that descriptor or its buffer until the engine clears OWN.
> Symmetrically, software does not re-arm a descriptor without first
> observing OWN clear. Every span a DMA engine is told to read or
> write — address **and** length — lies inside the driver's own
> linear memory, and the descriptors that say so are not storable by
> the driver.

**Consequence**: no frame is silently lost to software overwriting a
completed descriptor, and no in-flight frame is corrupted by software
reusing a buffer the engine is still reading.

**Why this exists**: builds 110–152 re-armed each RX descriptor
**twice** — once in `RxToken::consume`, once from a vestigial
`PREV_YIELDED` hedge in the next `receive()` — and `vf2_rx_rearm`
writes OWN unconditionally. A frame delivered between the two re-arms
had its descriptor overwritten and was discarded before smoltcp ever
saw it, and before any counter incremented. Build 152 on silicon logged
`StRa=182` against `StRf=91` — exactly 2:1 — while the resulting
intermittent packet loss was being attributed to RGMII analog margin.
Separately, the TX token minted by `receive()` skipped the ownership
check that `transmit()` performs, so a full ring meant writing over a
buffer the GMAC was actively transmitting.

**Enforcement**: `receive()` re-arms nothing; `consume`/`Drop` re-arm
exactly once per token. `Vf2NicTxToken::consume` re-checks OWN and
falls back to a non-DMA scratch buffer rather than overwrite a live
slot. `StRa` must track `StRf` 1:1 in the periodic counter dump — a 2:1
ratio is this bug returning. Two counters make violations visible:
`C_RX_REJECTED` and `C_TX_DROPPED`.

**Status — ordering enforced; address containment NOT enforced.**

*Ordering.* A Tier-2 WASM driver structurally cannot emit `fence`,
and a function call across the wasm→native boundary is not a memory
barrier (despite comments in this driver having claimed so since
build 107). The kernel's `net_mmio_write32` host fn now emits
`fence w,o` before every device write, which orders descriptor stores
ahead of the doorbell (Linux's `__io_bw()` before `writel`). Still
open for any second SoC: padding the descriptor rings to a cache line
(they are `align(16)` with 16-byte descriptors, so four share a line,
which makes naive cache maintenance actively wrong), and confirming
the peripheral's IO-coherence, which is a per-SoC, per-peripheral
property.

*Address containment* — "every physical address handed to a DMA
engine lies inside the driver's own linear memory" — **was enforced
by nothing** until ADR-002 step 1 (status below). The driver computed
physical addresses itself (`lin_mem_base()` + offset) and wrote them
into descriptors and DMA list-address registers; `net_mmio_write32`
checked the register, not the value. The GMAC has no IOMMU. A driver that violates this half of
the invariant can make the device read or write any physical address,
kernel memory included. See `security-model.md` §"DMA" for the threat
and the required fix (kernel-owned DMA addressing), decided in
`adr/ADR-002-network-layering.md` step 1.

*Status of that fix.* **VirtIO (QEMU): enforced.** The descriptor
tables live in kernel memory (`mmio::dma_mem`), not in the driver's.
The driver names a buffer by linear-memory offset and length through
`wari::nic_dma_set_buf`; `cap::dma::nic_dma_set_buf_impl` checks the
span and the descriptor index (`wari_validate::dma`, host-tested) and
writes the whole descriptor — address, length, direction — itself.
`nic_attach_queue` claims the table and programs it into the device.
The registers that decide what the device walks are the kernel's too:
`net_mmio_write32` refuses every VirtIO queue register — addresses,
`QueueSel`, `QueueNum`, `QueueReady`, `QueueNotify`
(`BoardDescriptor::dma_addr_regs`) — and accepts `DriverFeatures`
only with the bits that leave the ring layout alone
(`BoardDescriptor::write_masks`: no `EVENT_IDX`, `INDIRECT_DESC`,
`RING_PACKED`). A queue that is still ready cannot be re-attached. A
live descriptor is rewritten through a state that names nothing
(`mmio::dma_mem::store`), and a re-aim is refused if pairing any
address the descriptor has named since the claim with any length it
has named would leave the driver's memory (`DescExtent`) — a device
need not read a descriptor in one step, nor between two rewrites. The doorbell is ordered after the descriptor
stores (`fence w,o`). The driver's self-check at
init makes six attempts that must be refused (the sixth: a GMAC ring
operation on this VirtIO board) and will not bring the device up if
any is accepted (`tests/security/tests/dma_escape.rs`);
`dma_kernel_rings.rs` proves the device really uses the kernel's
tables by passing a frame through each DMA direction.

Not covered (both NICs): a ring is never released (the net driver is
a boot singleton, INV-14); physical addresses are formed from the
linear memory's base at call time, which is only sound while that
memory does not move — the driver modules contain no `memory.grow`,
and nothing yet forbids one that did; and the driver can still *read*
the ring registers (and on the GMAC the current-buffer registers), so
it can learn physical addresses. Containment does not rest on their
secrecy: knowing an address gives the driver no way to aim the engine
at it.

An earlier version of this fix wrote the validated address into a
descriptor that stayed in the driver's linear memory. That was not
containment: the driver could overwrite the address or the length
afterwards with an ordinary store, and read the address to learn its
physical base. It is why the tables moved.

**GMAC (VF2): enforced in code; the silicon run is pending.** Same
mechanism, DWMAC4 descriptors. The two rings live in `mmio::dma_mem`;
`nic_attach_ring` (`cap::dwmac`) claims one and programs, through
`mmio::dwmac`, the list address, the ring length, `DMA_CH0_CONTROL`
(zero: no descriptor skip, no split header) and the receive buffer
size `RBSZ`. `nic_dma_set_buf` writes `RDES`/`TDES` words from an
offset: a receive buffer must be exactly `RBSZ` long (the engine fills
that much whatever the descriptor says), a transmit length must fit
`TDES2`, a receive buffer must start on a 16-byte boundary, and a
descriptor the engine still owns (OWN set) is refused. The engine
also reads descriptors it does not own (it fetches the one at its
position and suspends on OWN=0), so a rewrite is safe only because
of a **per-SoC assumption**, recorded here beside `dma_coherent`: the
engine fetches a 16-byte descriptor in one coherent read of its
64-byte-aligned cache line, and cannot pair the new OWN bit with the
old address words. A third SoC re-decides it. `nic_ring_kick` moves the tail pointer after a
`fence w,o`; `nic_ring_rewind` re-points a stopped channel for the
receive-wedge recovery; `nic_dma_status` returns only the status word
(words 0-1 of an unwritten-back descriptor are the physical address).
`net_mmio_write32` refuses the list, tail, length and control-0
registers, the other channels and GMAC0's whole DMA block
(`dma_addr_regs`); accepts the channel control registers only without
TSO/enhanced descriptors and with `RBSZ` unchanged (`write_masks`,
which gained a required-value field); refuses those control registers
until both rings are attached, and the DMA reset plus the clock/reset
windows after (`needs_attach`, `frozen_after_attach`): a start before
attach would walk the reset list address 0, and a reset after it
clears the kernel's registers. `lin_mem_base` is gone from the kernel:
no Tier-2 module can ask for its physical base, and a driver that
imports it fails to instantiate (`tests/security/tests/no_physical_base.rs`
checks that the shipped drivers do not). The driver's self-check makes fourteen attempts that must be
refused on silicon (`vf2_inv25_self_check`: `DMAo`, `DMAl`, `DMAb`,
`DMAx`, `DMAn`, `DMAw`, `DMAz`, `DMAs`, `DMAt`, `DMAr`, `DMAc`,
`DMAk`, `DMAa`), plus `DMAe` before attach (starting the engine). QEMU cannot run this
path; the pure decisions are host-tested in `wari_validate`.

### INV-26 · A Driver Socket Lives Exactly As Long As a Cap Names It *(Phase 2)*

> A driver socket created through `net_socket_create` stays open
> while its kernel `Socket` object has at least one capability naming
> it, and is closed, and the object freed, when the last cap goes —
> by `net_socket_close`, `cap_delete`, `cap_revoke` or the death of
> its holder.

**Why it is an invariant and not a convention.** Every socket host
function resolves the driver handle through the cap's `Socket` object.
If the object outlives the driver socket (closed under a remaining
copy), the stale cap names whatever the driver next assigns that
handle to — possibly another tenant's socket. If the driver socket
outlives the object (cap dropped without a close), the socket is
allocated forever: the driver has four for the whole board.

**Enforcement.** `wari_cap::revoke::dec_refcount` does not free a
`Socket` at refcount zero; it leaves it *capless*. The kernel drains
capless sockets in one place, `cap::syscall::close_capless_sockets`
(driver close, then free), called after every operation that can drop
a Socket cap and at tenant teardown. Called on behalf of the net
driver itself the drain is deferred to the next caller, because the
driver's wasmi store is live on that stack.

**Tests.** Host: `wari-cap` `revoke` tests (`socket_losing_its_last_cap_stays_until_taken`,
`socket_with_a_remaining_cap_is_not_taken`, `take_drains_every_capless_socket_and_only_those`,
`revoking_a_net_cap_leaves_its_sockets_capless_not_lost`). QEMU and
silicon: `apps/sockleak`, read by
`tests/security/tests/socket_cap_lifetime.rs` and
`socket_release_on_fault.rs`.

**Not covered.** A living tenant may still hold every socket the
driver has: there is no per-tenant quota. If the driver itself fails
to close a socket the kernel reports it on the console and the driver
socket may stay allocated; the kernel object is freed regardless. The
boot self-test's own driver socket (`runtime::run_tier2_net`) has no
`Socket` object and is outside this invariant.

### INV-28 · One Address Space per Process *(Phase 2, ADR-004 step 2)*

> Every U=1 page is mapped in exactly one address space, at one VA,
> and is owned by that space: it was allocated for it by
> `AddressSpace::map_zeroed` and returns to the allocator only when
> the space is destroyed. Every space maps the kernel exactly as the
> kernel root does, U=0. (Shared memory granted by an explicit `Frame`
> capability will be the one exception; it does not exist yet.)

**Why it is an invariant and not a convention.** The MMU is the second
of Wari's isolation layers (the WASM validator is the first). If a
page could be U=1 in two spaces, a bug in one process's runtime — the
case ADR-004 exists for — would reach the other process's memory. If a
space's kernel half differed from the kernel root, a trap taken in
that space could fault in the kernel.

**Enforcement.** `kernel/src/mem/uspace.rs` is the only code that
creates U=1 leaves. `map_zeroed` allocates a fresh page for every
mapping and refuses to remap a VA (`InvalidArgument`); the pure check
`wari_mem::uspace::check_user_page` refuses VAs outside the user
window (root slot 128, `0x20_0000_0000`, 1 GiB) and non-user or
GLOBAL flags. `check_user_page` also refuses W without R (reserved) and W+X (a
process cannot write code it then runs). `create` copies every kernel root entry except the
window and refuses to build a space if the kernel root uses the
window. The kernel root is frozen after `kvm::init` — nothing adds a
root-level entry later — so the copies never go stale (seL4 relies on
the same property for its kernel window). The kernel writes a
process's pages only through their identity-mapped PA, which is U=0;
`sstatus.SUM` stays 0.

**Tests.** Host: `wari-mem` `uspace` tests (window bounds, refusals,
which slots are the kernel's). QEMU and silicon: the boot self-test
in `kernel/src/umode.rs`, read by
`tests/security/tests/umode_cross_space.rs` — process B reads its own
page (control), process A reads the same VA and is killed by a load
page fault, B's page is unchanged, and destroying both spaces returns
every page; a remap, an out-of-window VA and kernel flags are refused.

**Not covered.** All spaces share ASID 0 and every switch flushes the
whole TLB, which is also what makes dropping an inactive space safe:
none of its translations can still be cached. When spaces get their
own ASIDs (step 2's second PR) the drop must flush that ASID before
freeing pages. Only the boot self-test creates spaces until step 3.

### INV-31 · The Kernel Reads a Process Only Through Its IPC Buffer *(Phase 2, ADR-004 step 3)*

> Data a U-mode process hands the kernel travels through one page, its
> IPC buffer, at the fixed VA `wari_abi::umode::IPC_BUFFER_VA`. A
> syscall names only a length, never a pointer; the kernel reads at
> most `IPC_BUFFER_LEN` (one page) from offset 0, through the page's
> identity-mapped PA, and only if the active space maps a user data
> page (R+W, not X) there.

**Why it is an invariant and not a convention.** Every pointer a
process can hand the kernel is a place the kernel might be made to
read or write on its behalf — Linux's `copy_from_user` and its
`access_ok` checks are a long history of exactly that. With one
fixed page there is nothing to range-check but a length, and nothing
the process can name that is not its own. This is seL4's IPC buffer,
chosen over Linux's model (ADR-004 step 3, decision D1).

**Enforcement.** `wari_sched::utrap::decide` turns `SYS_WRITE` into
`UserTrap::Write { len }` only for `fd == FD_STDOUT` and
`len <= IPC_BUFFER_LEN`; anything else is answered with an error value
(`InvalidArgument`), and the process is not killed.
`kernel/src/mem/uspace.rs::with_current_ipc_buffer` walks the active
root at `IPC_BUFFER_VA`, accepts the leaf only through the pure
`wari_mem::uspace::ipc_buffer_page` (user, R+W, not X, page aligned)
and re-checks the length before building the slice; a space with no
IPC buffer gets `NotMapped`. Compile-time asserts keep the VA a page
inside the user window. `sstatus.SUM` stays 0 (INV-28).

**Tests.** Host: `wari-abi` (numbers and the buffer's size and
alignment), `wari-sched` `utrap` (a write of 0 and of exactly one page
is accepted; one byte more, `u64::MAX`, and other descriptors are
refused; numbers come from `wari-abi`), `wari-mem` `uspace`
(`ipc_buffer_page` takes only a user data page). QEMU and silicon: the
boot self-test's IPC-buffer stub, read by
`tests/security/tests/umode_ipc_write.rs` — its message reaches the
console through `SYS_WRITE`, which returns the length, and a length
one byte past the buffer, another descriptor and an unknown syscall
number all come back as errors; a process with no IPC buffer, and one
whose IPC-buffer VA holds code, get `NotMapped` from `SYS_WRITE`.

**Not covered.** `SYS_WRITE` has no capability gate yet: only the
kernel's own self-test stubs run in U-mode until the process record
lands (step 3b), which brings the same console-capability check WASI
`fd_write` makes. The bytes reach the console unfiltered, as WASI
`fd_write`'s do. The write busy-waits on the UART with interrupts
masked — up to ~0.36 s for a full page at 115200 baud on the VF2 — so
a process looping on full-page writes would hold the hart; harmless
while only the self-test's 51-byte write exists, and to be closed in
step 3b before any untrusted process runs (a per-call byte cap with a
short count, as the return value already allows, or the Tier-2 UART
queue WASI `fd_write` uses).

### INV-32 · A Tier-2 Driver's Internal State Is Touched by One Thread, One Export at a Time *(Phase 2)*

> A Tier-2 driver's own `static mut` state — in the net driver
> `INTERFACE`, `SOCKETS`, `DEVICE`, `NEIGHBORS`, the socket buffer
> pool, the VirtIO ring indices and buffers, and `vf2_state` — is only
> ever accessed from inside one call to one of that driver's exports.
> The driver is a single `wasm32` instance with no threads, and the
> kernel never enters it reentrantly (INV-14), so at any moment at most
> one export, and nothing else, is running in its linear memory.

**Why it is its own invariant.** INV-14 is about the kernel's handle
to the driver; this is about the driver's statics, inside its sandbox.
The arguments differ and so do the ways they fail. A wrong `&mut` to a
driver static is undefined behaviour *inside the driver*: wasm bounds
it to the driver's linear memory, so it cannot reach the kernel or
another tenant, but it can corrupt the driver's own rings and sockets
— the data path every tenant shares. The kernel handle's failure is
kernel UB.

**Enforcement.** `wasm32-unknown-unknown` without the `atomics` /
shared-memory features has one thread. The kernel enters a driver only
through its INV-14 handle, which is never entered reentrantly. Inside
the driver, no `&mut` to a static outlives the export call that made
it (most accesses go through `addr_of_mut!`; plain assignments to
index statics such as `RX_AVAIL_NEXT` are single statements).

**When this breaks**: the driver moves to U-mode (ADR-004 step 6) —
still one instance per process, but the rule must then be restated for
that process; more than one instance of the same driver module sharing
memory; wasm threads; an export that calls back into another export of
the same driver through a host function.

**Tests.** The same tripwire as INV-14
(`tests/security/tests/tier2_no_reentry.rs`). There is no runtime
test that could observe two exports at once, because the structure
makes it impossible to construct.

### INV-33 · The Derivation Tree Is Written Only by `wari-cap`, and Its Links Are Exact *(Phase 2, ADR-006)*

> Every CSpace slot carries, next to its cap, a first-child link and
> next / previous sibling links (`wari_cap::tree`). Every non-root cap
> is listed exactly once, in its parent's child list; a root and an
> empty slot are in no list and have no links. The links change only
> inside `wari_cap::revoke::{insert, delete, revoke}` and
> `CSpace::insert_root`, and each of those leaves them exact.

**Prior art**: the left-child right-sibling representation of a tree
(Knuth, TAOCP vol. 1, §2.3.2); seL4's mapping database (`cteInsert`,
`cteDelete`, `cteRevoke`), whose invariants are part of the seL4
abstract specification (Klein et al., SOSP '09).

**Consequence**: `revoke` follows the links instead of scanning every
slot of every CSpace. It costs O(size of the subtree), and `delete`
costs O(children). Neither depends on `MAX_PROCS` (ADR-006). The walk
is stackless, so there is no recursion depth to bound. A link that went
stale would send a revoke into an unrelated cap, which is why
exactness is an invariant rather than a cache.

**Enforcement**:
- **Visibility.** `CSpace::{slots, generations, links}` are
  `pub(crate)`. The kernel cannot write a slot except through the API
  above: it reads with `CSpace::get` and `CSpace::generation`, and
  every kernel install goes through `insert` / `insert_root` (mint,
  copy, `net_socket_create`, the boot root caps). The compiler enforces
  this, which is stronger than a proof harness over call sites.
  - **The one gap is replacing a whole `CSpace` value.** `CSpace::new()`
    is public, because the kernel's static needs it. The kernel's only
    reset, of a reused proc id in `install_tier1_grants`, goes through
    `wari_cap::revoke::reset_isolated`. That function refuses the reset
    if any of the CSpace's caps has a parent or a child in another
    CSpace. Reviewers must reject any new whole-value assignment.
- **Kani** (`wari-cap/src/proofs.rs`), on every tree of four caps
  (all 6 shapes, every node as the target) spread over different
  CSpaces. Verified with Kani 0.68; they need
  `--cbmc-args --max-field-sensitivity-array-size 256` (see the
  harness comment) and take about 7, 28 and 28 minutes. Dropping the
  `prev` update from `attach_first` makes the first one fail:
  - `insert_links_each_cap_under_its_parent`;
  - `revoke_empties_exactly_the_subtree`;
  - `delete_hands_the_children_to_the_grandparent`.
- **Property test** `oracle::tests::linked_tree_matches_the_scan_oracle_on_random_sequences`.
  It runs 10 000 random insert / mint / copy / delete / revoke sequences
  through the links and through the former scan, which is kept as the
  oracle. It requires identical slots, generations and refcounts after
  every step, and `tree::check` (all five structural properties) holds.
  It also asserts that the interesting shapes occur thousands of times:
  revokes clearing three or more caps, deletes with children in another
  CSpace, deletes of a root with children, and refused inserts.
- **Unit tests** in `wari_cap::revoke::tests`, including:
  - `revoke_clears_a_chain_through_every_slot`: 4 096 deep, with no
    stack growth;
  - `reset_isolated_refuses_a_cspace_linked_to_another`.

**When this breaks**:
- Code outside `wari-cap` assigns a whole `CSpace` value instead of
  calling `reset_isolated`.
- Since ADR-006 step 2, every module cap is a child of a kernel
  authority in proc 0. So `reset_isolated` refuses any CSpace that has
  ever held a grant, and a reused proc id needs a revoke-based teardown
  first (tracked with the process-exit teardown). Today no proc id is
  reused: `modreg` allocates only ids whose process-table entry is
  empty, and nothing empties one. A reused id would make the spawn fail
  safely with `InvalidArgument`; it would not inherit caps.
- An `install_tier1_grants` that fails after its first grant. The
  CSpace keeps its partial grants and stays linked to proc 0. The proc
  id is still free in the table, and `modreg` hands out the lowest free
  id, so every later spawn would land on it and fail. It is
  unreachable today: once boot cap-init has run, every grant's
  preconditions hold. The revoke-based teardown removes the case.
- `MAX_PROCS` reaches 256. `SlotRef` packs `(proc, slot)` into 16 bits
  with `u16::MAX` as NIL, so `(255, 255)` would alias NIL. A
  compile-time assertion in `wari_cap::tree` fails first.

### INV-24 · Wire-Format Literals Are Derived, Never Transcribed *(Phase 1c)*

> Any byte sequence a driver places on a physical medium is
> **constructed** from the same named constants the rest of the driver
> uses for those values — never typed out as a literal that a human
> keeps in agreement with a comment. The construction lives in a pure,
> host-tested builder (`wari-net-wire`), and the builder's contract is
> pinned by tests that assert independently written expectations rather
> than the builder's own constants.

**Consequence**: a platform change updates every frame automatically. A
reader can verify a frame is correct by checking one constant, instead
of decoding hex against prose.

**Why this exists**: `VF2_FIRST_PKT` was 64 hand-transcribed bytes with
a prose layout comment. Nothing tied the bytes to the comment, and
nothing tied either to the platform's real MAC and IP. Both drifted: the
frame kept the GMAC0 MAC (`…:84`) after the driver moved to GMAC1
(`…:85`), and carried an IP from a subnet the test network had not used
since build 120. The frame's stated purpose was to elicit a reply from
the switch; it had been asking an unanswerable question on a
nonexistent subnet for months. No test could have caught it, because a
byte array carries no contract. The MAC existed in three places and the
IP in two.

**Enforcement**: frames come from `wari_net_wire::*` builders, which
take typed inputs and are exercised by host tests (`cargo test -p
wari-net-wire`). Deployment values live once, in `netcfg`. A literal
frame reappearing in driver code is a review failure — the smell is any
`[u8; N]` initialized with hex that is destined for a DMA buffer.

**When this breaks**: a protocol needing runtime-variable framing (TCP
options, fragmentation) outgrows const builders. At that point the
builder takes parameters rather than the caller taking a byte array —
the invariant survives, its implementation changes. Bringing up a third
board also wants `netcfg` supplied by the platform (device tree or
EEPROM) rather than a `cfg` ladder; that strengthens this invariant
rather than weakening it.

### INV-13 · Tier-2 Bytecode Is Signature-Verified Before Instantiation *(Phase 0; generalizes into INV-11 in Phase 1)*

> Any `.wasm` bytecode loaded at Tier 2 passes signature verification
> against the kernel's compiled-in ed25519 `ACCEPTED_PUBKEY` (the
> production key, or the dev key under `--features dev-keys` — never
> both; see `security-model.md`, "Signing keys") before a
> wasmi `Module::new()` is constructed from it. Verification failure
> aborts the load and the kernel halts in Phase 0 (no Tier-2 driver =
> no I/O).

**Consequence**: every `Tier::Two` instance reachable by the runtime
has passed signature check in this boot.

**Where it is attacked** (PM-128): the check is `wari_sign::verify_with`
(pure crate; `kernel/src/runtime/sign.rs` only supplies `ACCEPTED_PUBKEY`).
`wari-sign/tests/hostile_envelopes.rs` runs on the host: every
truncation, every single bit of the envelope, trailing bytes, a
signature moved to another payload or signer, a non-canonical S, a
small-order trusted key, and a seeded mutation loop whose only accepted
input is the original. `tests/security/tests/signing_key_custody.rs`
covers the kernel wiring under QEMU.

**When this breaks**: Phase 1 adds pubkey registries and signed
manifests (INV-11's full form). Phase 0's single-pubkey fast path is
replaced.

### INV-14 · Each Tier-2 Driver Handle the Kernel Holds Is a Boot-Installed Singleton, Never Entered Reentrantly

> The kernel holds one handle per Tier-2 driver — the driver's
> `wasmi::Instance`, its `Store` and the typed export handles — in a
> static `Option<…>` installed exactly once at boot:
> `TIER2_UART` (`runtime::tier2_uart::install`) and `TIER2_NET`
> (`runtime::tier2_net::install`). Every later call
> (`tier2_uart::write`; `tier2_net::poll` and the `socket_*` calls)
> takes `&mut` to that static and relies on INV-1 (single hart) for
> exclusivity. **No path that runs while a driver export is executing
> enters any Tier-2 handle or the scheduler**: not the host functions
> given to Tier-2 drivers (`runtime/host_fns.rs` and the `cap` code
> they call), not the interrupt path (`trap.rs` → `mmio/plic.rs`), and
> not the kernel console (`kputc.rs`, raw UART MMIO, never the Tier-2
> UART).

**Why the no-reentry clause is part of the invariant.** INV-1 rules
out a second hart, not a second caller on the same hart. If a host
function, an interrupt handler or `kprintln!` called into a Tier-2
handle while that driver's export was running, the kernel would hold
two `&mut` to the same `Store` — undefined behaviour in the kernel,
reachable from whatever the driver or the device does. Today no such
path exists, with one guarded exception. A driver's `cap_revoke` and
`cap_delete` imports run the INV-26 drain
(`cap::syscall::close_capless_sockets`), which closes sockets *in the
net driver* through `tier2_net::socket_close`; the drain returns
without doing anything when the caller is a Tier-2 driver, so a
driver's capless sockets are closed by the next drain from Tier-1 or
from tenant teardown instead. Every other host-function path reaches
only `cap` bookkeeping, `error`, `validate`, `board` and
`mmio::dma_mem`. The interrupt path reaches the UART, the PLIC, SBI
reset and the notification pool (`cap::object_pools`, signalled from
the IRQ); the latter is INV-1's known exposure, not a Tier-2 handle.
The clause makes keeping it that way a rule.

**Enforcement.** `install` is `unsafe` with a one-call contract.
Single accessor per handle (`tier2_net_slot` for every `TIER2_NET`
access; the `TIER2_UART` accesses in `tier2_uart.rs`). The Tier-2
guard at the top of `close_capless_sockets`. Source tripwire:
`tests/security/tests/tier2_no_reentry.rs` fails if the host-function,
`cap`, interrupt or console modules start naming a Tier-2 handle or
the scheduler, or if that guard disappears.

**Consequence**: the WASI `fd_write` host fn (Tier-1) and the Tier-1
socket syscalls reach the singletons without locks; cross-tier
marshaling is a synchronous, single-threaded sequence.

**When this breaks**: SMP (INV-1's failure mode: every call site needs
a per-hart instance or a lock; ADR-001's multikernel gives each hart
its own kernel, which keeps this per-hart). A second `install` would
silently shadow the first and leak its `Store`. A host function that
needs another driver (e.g. the net driver logging through the Tier-2
UART) must not be added without a queue in between.

**Not covered**: the driver's *own* statics, inside its sandbox — that
is INV-32.

---

## Per-file sites

*(Populated as the kernel is cherry-picked.)*

| File                                    | Site                               | Invariant | Rationale |
|-----------------------------------------|------------------------------------|-----------|-----------|
| `kernel/src/main.rs` (`kmain` wfi loop) | `wfi` after banner, pre-runtime    | INV-7     | S-mode WFI |
| `kernel/src/main.rs` (`panic` handler)  | `wfi` in panic halt loop           | INV-7     | S-mode WFI |
| `kernel/src/boot.S`                     | Boot asm: hart-id select via `auipc`+`ld` of `_boot_hart_id_addr` (PC-relative `.dword` of linker-defined `_boot_hart_id`), `.bss` zero, stack setup, call into `kmain`, `wfi` park | INV-7 | Privileged asm in S-mode; `R_RISCV_64` reach lets the hart-id constant address absolute-0/1 symbols where `la` would overflow |
| `kernel/src/mmio/volatile.rs`           | `VolatilePtr::new` construction; `read` / `write` volatile ops    | INV-3 | Typed MMIO access — the one module where raw volatile lives (R3) |
| `kernel/src/mmio/uart_ns16550.rs`       | `VolatilePtr::new` calls for THR / IER / FCR / LCR / MCR / LSR via `reg(index)` (`UART_BASE + index * UART_REG_STRIDE`); `init()` writes IER/LCR/FCR/MCR to bring the device up | INV-3 | NS16550 (QEMU, stride 1) / DW8250 (VF2, stride 4) UART registers; init sequence required by JH7110, no-op-safe on QEMU |
| `wari-mem/src/page_alloc.rs` (`get`)    | `&mut *addr_of_mut!(ALLOC)` returns global allocator               | INV-1, INV-8 | Single-hart kernel + post-init accessor |
| `wari-mem/src/page_alloc.rs` (`install`)| `addr_of_mut!(ALLOC).write(..)` boot-time install                  | INV-1, INV-8 | Called once during boot, interrupts off |
| `wari-mem/src/page_alloc.rs` (`zero_page`) | `write_volatile` over a 4 KiB page                              | INV-5 | Allocator-returned PA is identity-mapped RW |
| `wari-mem/src/page_table.rs`            | *No `unsafe` blocks.* INV-9 has no site: `walk()` takes a `read: FnMut(usize) -> u64` closure rather than reinterpreting `&[u8]` as `&Pte`, so the slice-to-struct alignment caveat from goose-os `unsafe-audit.md` follow-up #1 (which targets `elf.rs`, not cherry-picked into Wari) is structurally avoided. | — | — |
| `kernel/src/mem/kvm.rs` (`init`, ~120)  | `csrw satp` write                                                  | INV-7        | Privileged S-mode CSR write that turns paging on |
| `kernel/src/mem/kvm.rs` (`init`, ~120)  | `sfence.vma zero, zero`                                            | INV-7        | TLB flush ordering after satp write (R6) |
| `kernel/src/mem/kvm.rs` (`init`, ~70)   | `page_alloc::install` from linker syms                             | INV-4, INV-5, INV-8 | Heap range `[_end,_heap_end)` is kernel-writable; one-time post-init install |
| `kernel/src/mem/kvm.rs` (`read_pte`/`write_pte`, ~190/~200) | `read_volatile`/`write_volatile` on PTE slots          | INV-5        | PTE slot lives in an allocator-owned identity-mapped page |
| `kernel/src/trap.rs` (`handle_trap`, ~115) | `&mut TrapFrame` parameter                                      | INV-2        | Trap-frame exclusivity during S-mode service |
| `kernel/src/trap.rs` (`install`, ~95)   | `csrw stvec` write                                                 | INV-7        | Privileged S-mode CSR write |
| `kernel/src/trap.rs` (`ack_timer`, ~150)| `csrc sip` clear                                                   | INV-7        | Privileged S-mode CSR clear |
| `kernel/src/trap.S` (`_trap_entry`)     | Privileged register save/restore + `sret`                          | INV-7        | S-mode trap-vector asm |
| `kernel/src/trap.S` (`_trap_entry` U-mode path, `__umode_enter`) | `sscratch` swap, `sret` to U-mode, leave path restoring the kernel context | INV-2, INV-7 | U→S entry on the kernel stack; GPRs zeroed before entering U-mode (ADR-004 step 1) |
| `kernel/src/trap.rs` (`install`)        | `csrw sscratch, zero`                                              | INV-2, INV-7 | Marks "kernel running" before the first trap |
| `kernel/src/trap.rs` (`handle_user_trap`) | `&mut TrapFrame` parameter                                       | INV-2        | Trap-frame exclusivity during U-mode trap service |
| `kernel/src/mem/uspace.rs` (`switch_to`, `current_root`) | `csrw satp` + `sfence.vma zero, zero`; `csrr satp`        | INV-7, INV-28 | Every root switched to maps the kernel as the kernel root does; full flush because all spaces share ASID 0 (R6). Feature `umode` |
| `kernel/src/mem/uspace.rs` (`with_current_ipc_buffer`) | slice over the active space's IPC-buffer page through its identity alias | INV-2, INV-5, INV-6, INV-28, INV-31 | At most one page, only a user data page the active space maps at `IPC_BUFFER_VA`; the process is stopped in its trap. Feature `umode` |
| `kernel/src/mem/kvm.rs` (`free_page`, called by `uspace`) | `page_alloc::get`                                | INV-1, INV-8 | Allocator installed by `init` before any address space exists. Feature `umode` |
| `kernel/src/umode.rs` (`self_test`, `new_process`, `ipc_buffer_write`, `ipc_buffer_missing`, `cross_space_read`, `run`) | linker-symbol reads; copy and volatile read/write of fresh pages through their identity alias; `fence.i`; `__umode_enter` | INV-2, INV-4, INV-5, INV-7, INV-28 | Boot self-test; each stub runs in its own address space, destroyed afterwards. Feature `umode` |
| `kernel/src/umode.rs` (`linker_bytes`)  | slice from two linker symbols                                      | INV-4        | Both symbols bound one stub in `.rodata`, mapped and immutable. Feature `umode` |
| `kernel/src/umode_bench.rs` (`rdtime`, `probe_asid`, `sbi_set_timer`, `ecall_ticks`) | `rdtime`; `csrr`/`csrw satp` + `sfence.vma`; SBI `ecall`; `linker_bytes` | INV-4, INV-7 | ASID probe keeps root and mode, kernel PTEs are GLOBAL, TLB flushed after restoring `satp` (R6); `set_timer(u64::MAX)` never fires. Diagnostic feature `umode-bench` only |
| `kernel/src/mem/kvm.rs` (`init`, runtime-heap symbols) | `sym_addr(&_runtime_heap_start/_end)`             | INV-4        | Linker-symbol addresses for the bump arena |
| `kernel/src/mem/kvm.rs` (`init`, end)   | `runtime::heap::init(runtime_heap_start, runtime_heap_end)`        | INV-1, INV-12 | One-time boot install of the bump arena |
| `kernel/src/runtime/heap.rs` (`init`)   | `static mut HEAP_CURSOR/HEAP_END` write                            | INV-1, INV-12 | Single-hart boot-only init of the arena |
| `kernel/src/runtime/heap.rs` (`alloc`)  | `static mut HEAP_CURSOR` read/write                                | INV-1, INV-12 | Single-hart cursor advance, post-init |
| `kernel/src/runtime/heap.rs` (`alloc`, `dealloc`) | `static mut SMALL_INDEX` take/free through a raw pointer | INV-1, INV-12 | Single-hart pool bookkeeping; `free` refuses an index not taken |
| `kernel/src/runtime/heap.rs` (`room_to_suspend`, `small_blocks_in_use`) | `static mut SMALL_INDEX` count read | INV-1, INV-12 | Single-hart read, no reference outlives the call |
| `kernel/src/runtime/tier1_pool.rs` (`note_ipc_block`) | `static mut IPC_BLOCKS` increment              | INV-1        | Scheduler step path only, never from an interrupt handler |
| `kernel/src/runtime/sign.rs` (`verify` → `wari_sign::verify_with`) | ed25519 verify of envelope vs. `ACCEPTED_PUBKEY`                   | INV-13       | First gate before any Tier-2 wasmi parse |
| `kernel/src/mmio/dma_mem.rs` (`claim`, `write_desc`, `read_desc`) | `static mut STATE` read/write (ring owner, entry count) | INV-1 | Single-hart host-fn context; raw pointers only, no reference to the static |
| `kernel/src/mmio/dma_mem.rs` (`store`, `read_desc`, `claim`) | Volatile 64-bit access to `static mut MEM` (kernel-owned DMA descriptor tables) | INV-1, INV-25 | Bounds and alignment by construction; volatile because the device reads this memory |
| `kernel/src/mmio/dma_mem.rs` (`is_claimed`, `owned`, `admit_span`) | `static mut STATE` read; address-of `MEM`; `static mut EXTENT` update (also reset in `claim`) | INV-1 | Single-hart host-fn context; `STATE` is a Copy read; the one `&mut` is to an `EXTENT` element and does not outlive `admit_span` |
| `kernel/src/mmio/dwmac.rs` (`reg`) | `VolatilePtr::new` on a DWMAC4 register (`GMAC base + dwmac_reg` offset) | INV-3, INV-20, INV-25 | Base from the board descriptor, offsets fixed and inside the identity-mapped GMAC window; 4-byte aligned |
| `kernel/src/mmio/mod.rs` (`barrier_before_device_write`) | `asm!("fence w,o")` | INV-7, INV-25 | Unprivileged barrier ordering descriptor stores before the doorbell |
| `kernel/src/runtime/host_fns.rs` (`host_mmio_write8`) | `core::ptr::write_volatile` byte write to MMIO       | INV-3        | Validator-narrowed: only `is_uart_mmio_addr` addresses reach the volatile write; capability gate (`mmio_uart`) precedes |
| `kernel/src/cap/static_caps.rs`         | `Caps` construction + `caps_for` lookup                            | INV-1        | Plain-value caps; immutable post-load on a single-hart kernel |
| `kernel/src/cap/types.rs` (`Cap::derive`) | Pure-function rights check + kind/pool preservation                | INV-10, INV-15, INV-16 | Mint primitive; no `unsafe`; Kani-proven in `cap::proofs` |
| `wari-cap/src/cspace.rs` (`lookup`, `get`)  | Bounds-checked slot access                              | INV-18, INV-33 | Slot array private to `wari-cap` |
| `wari-cap/src/revoke.rs` (`remove`) | `saturating_add` on per-slot generation counter             | INV-17       | Anti-ABA; saturates at `u16::MAX`, where `insert` retires the slot (INV-17) |
| `kernel/src/mmio/plic.rs` (`init`)             | `csrs sie` to enable S-mode external interrupts             | INV-7        | Privileged S-mode CSR write; matches `trap::install` pattern |
| `kernel/src/mmio/plic.rs` (priority/enable/threshold/claim/complete) | `VolatilePtr<u32>::new` over PLIC_BASE-derived addresses | INV-3 | PLIC at fixed RV64 base 0x0c000000 |
| `kernel/src/mmio/plic.rs` (`bind_irq_to_notification`, `notification_for_irq`, `dispatch`) | `addr_of[_mut]!(IRQ_NOTIFICATION_BINDINGS)` static-mut access | INV-1, INV-8, INV-23 | Single-hart, post-init, read-only-after-bind boot table |
| `kernel/src/runtime/tier2_uart.rs` (`install`) | `addr_of_mut!(TIER2_UART)` write of the `Option<Tier2UartHandle>` singleton | INV-1, INV-8, INV-14 | One-time boot install of the Tier-2 UART driver handle, called from `runtime::run_tier2_uart` before any Tier-1 host fn dispatch |
| `kernel/src/runtime/tier2_uart.rs` (`write`)   | `addr_of_mut!(TIER2_UART)` mutable read; `Memory::write` into driver lin-mem; `TypedFunc::call` into driver `write` export | INV-1, INV-8, INV-14 | Single-hart post-init access to the singleton; cross-tier marshaling is bounds-checked by wasmi |
| `kernel/src/runtime/wasi.rs` (`host_fd_write`) | `unsafe { tier2_uart::write(&bytes[..n]) }` call from Tier-1 host fn dispatch | INV-1, INV-8, INV-14 | The Tier-1 → Tier-2 → MMIO marshaling chain; capability gate (`caps.stdout`) and fd validation precede |
| `kernel/src/runtime/tier2_net.rs` (`install`) | `addr_of_mut!(TIER2_NET)` write of the `Option<Tier2NetHandle>` singleton | INV-1, INV-8, INV-14 | One-time boot install from `runtime::run_tier2_net`, after the driver's `_start` |
| `kernel/src/runtime/tier2_net.rs` (`tier2_net_slot`, and its callers `poll`, `socket_*`) | `&mut *addr_of_mut!(TIER2_NET)`; typed calls into the driver's exports | INV-1, INV-8, INV-14 | Single accessor; callers are the idle loop, the boot socket self-test in `runtime::run_tier2_net` and Tier-1 socket syscalls, never code that runs under a driver export (`tier2_no_reentry.rs`) |
| `drivers/net/src/lib.rs` (`nic_iface::init`, `nic_iface::poll`, socket pool) | `addr_of_mut!` to `INTERFACE`, `SOCKETS`, `DEVICE`, `NEIGHBORS`, `SOCKETS_STORAGE` and the buffer pool | INV-32 | Inside the driver sandbox; one export at a time touches them |
| `drivers/net/src/lib.rs` (VirtIO `phy`, `vf2_phy`, `vf2_state`, `fill_first_pkt`, ring index statics) | reads/writes of the driver's ring buffers, indices and bring-up state; `read_volatile` of device-written ring fields | INV-32 (+ INV-25 for descriptor ownership) | Inside the driver sandbox; the device is the only other writer of the rings |
| `drivers/net/src/host.rs` (one safe wrapper per `wari` host import) | `unsafe extern` calls into kernel host functions | INV-14 (the host side never reenters a driver), INV-25 | The only place the driver calls an import; each wrapper's `SAFETY` names the kernel function and the checks it applies (`runtime/host_fns.rs`, `cap/`). `nic_dma_status` takes a `&mut u32`; `nic_attach_queue` and `nic_dma_set_buf` hand driver memory to the device, so they are `unsafe fn` and each call site carries its own `SAFETY` (INV-25). `drivers/net` and `drivers/uart` inherit the workspace lints (`undocumented_unsafe_blocks`); clippy is clean for `qemu`, `vf2 gmac1` and `vf2 gmac1 net-diag`, enforced by `make clippy-drivers`, part of `make check` |
| `kernel/src/runtime/loader.rs` (`load_tier1`)  | *No `unsafe` blocks.* The Tier-1 path is pure wasmi orchestration; the unsafe surface lives in `tier2_uart` (singleton) and `wasi` (delegating to that singleton). | — | — |

---

## Non-contributing crates (audit-exempt)

Crates in this list contain **no `unsafe`** and **no MMIO**. They are
pure data and logic, host-testable, and therefore introduce no
invariants. Phase-gate audits skip them for unsafe-block coverage but
still review them for R4 (API contracts) and test coverage.

| Crate       | Rationale |
|-------------|-----------|
| `wari-abi`  | Pure ABI constants + `SyscallError` enum + `into_retval`. No `unsafe`, no allocation, no MMIO. Host-testable with `cargo test -p wari-abi`. |

If any of these crates ever grow an `unsafe` block, they move out of
this list and every block gets an INV-N citation the same PR it lands.

---

## Enforcement

- `cargo clippy -- -D warnings` with `undocumented_unsafe_blocks = "warn"`
- Every PR that adds `unsafe` must update this file (CLAUDE §PR Workflow)
- Phase gate audits cross-check: for every `unsafe` in the codebase,
  is there a matching row in this file?

---

*Last updated: Phase 1c, May 2026. Last formal gate audit: Phase 0 —
`docs/audits/phase-0.md`. The Phase-1b capability invariants (INV-10,
11, 15–19, 23) are drafted and enforced in `kernel/src/cap/`; a Phase-1
gate audit is still pending.*
