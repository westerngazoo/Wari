# Attack classes against the Wari security harness

This document answers one question: for each family of attacks that has
broken other kernels, runtimes and network stacks, what stops it in
Wari, what tests that, and what is still open. It complements
[`security-model.md`](security-model.md) (the threat model) and
[`invariants.md`](invariants.md) (what each `unsafe` relies on).

The twelve classes were distilled from about sixty public attacks on
Linux, seL4, QNX, WASM runtimes and network stacks, and approved as the
harness catalog on 2026-12-17. State below is that of the tree this
file ships in.

**How to read "Status".** *Covered* means a test fails if the property
breaks. *Partial* means some of the surface is tested and the rest is
listed. *Open* means a known weakness, not yet fixed. *Out of scope*
means we do not claim the property, with the reason.

A green row is not a proof. Tests are adversarial examples run under
QEMU and on the host; QEMU does not model DMA coherence, device timing
or interrupt latency.

## Tests that do not attack

Six files in `tests/security` are Phase-0 placeholders: they boot the
ordinary `apps/hello` and assert that nothing panics. None performs the
attack its name describes, so none counts as coverage here:
`oom_bomb.rs`, `malformed_wasm.rs`, `mmio_bypass.rs`,
`host_fn_escape.rs` (superseded by `host_fn_sweep.rs`),
`page_fault_kill.rs` and `kernel_panic_absence.rs`. A green run of the
suite says nothing about a `memory.grow` bomb, a malformed module, a
forbidden import or an out-of-bounds load (PM-138).

Some other files are positive or structural checks (for instance
`dma_kernel_rings.rs`, `ring_drain_binding.rs` and
`cap_register_handle.rs`): they guard a property by construction and
send nothing hostile, so they are not listed as coverage either.

## Summary

| # | Class | Status |
|---|---|---|
| 1 | Trusting a foreign length, index or pointer | Partial |
| 2 | Stale handle after reuse | Partial |
| 3 | Resource exhaustion | Partial |
| 4 | Integer overflow or signedness | Partial |
| 5 | Residual state across tenants | Open |
| 6 | Validator differs from executor | **Open** |
| 7 | Races and double fetch | Partial |
| 8 | Side channels | Out of scope |
| 9 | Missing authentication, confused deputy | Partial |
| 10 | Unverified trusted base | Out of scope (partly) |
| 11 | Weak randomness | **Open** |
| 12 | Weak mitigations | **Open** |

## 1. Trusting a foreign length, index or pointer

*Examples:* wasmi CVE-2024-28123, io_uring CVE-2023-2598, AMNESIA:33,
OpenSBI CVE-2025-63913.

**Covered by:** `host_fn_sweep.rs` (every Tier-1 host function with the
same hostile values, and a guard that fails when a host function is
registered without a row) and `dma_escape.rs`.

**Missing:** the Tier-2-only host functions (`mmio_*`, `nic_*`,
`notification_*`, `drv_*`), which need a probe loaded as a signed
Tier-2 module; arguments that sit behind a capability the probe tenants
do not hold; RX frame lengths and malformed frames.

**Found here:** `ipc_recv` with a buffer outside linear memory stranded
the sender and could report a delivery that never happened (PM-133,
fixed).

## 2. Stale handle after reuse

*Examples:* Towelroot, PID reuse, seL4 badge and frame-capability reuse.

**Covered by:** slot generations (INV-17), the per-CSpace epoch in
`CapId` and its host properties against an oracle (`wari-cap`),
`socket_cap_lifetime.rs`.

**Missing:** nothing reuses a proc id yet. The kernel teardown that
will (PM-111) must first clear the ring-handle table or record the
epoch in it.

## 3. Resource exhaustion

*Examples:* Stack Clash, SegmentSmack / FragmentSmack, unbounded
kernel work, fuel bypasses.

**Covered by:** `fuel_exhaustion.rs`,
`recursion_bomb.rs`, `cap_chain_revoke.rs`, `ipc_block_no_leak.rs`,
`wasmi_stack_growth.rs`, `socket_release_on_fault.rs`.

**Open:** a recursion bomb costs about 4 MiB of kernel heap that is
never recovered (PM-123, pinned as a ceiling). A tenant that exits or
faults leaves its IPC peers blocked for good (PM-134).

**Missing:** SYN flood, fragment reassembly pressure.

## 4. Integer overflow or signedness

*Examples:* perf_event CVE-2013-2094, packet socket CVE-2017-7308,
SACK Panic.

**Covered by:** the `ptr + len` cases of `host_fn_sweep.rs`; saturated
slot generation and epoch in `wari-cap`; `wari-validate` unit tests.

**Missing:** ring sizing arithmetic in the NIC paths under hostile
configuration (Tier-2 only, see class 1).

## 5. Residual state across tenants

*Examples:* Dirty Pipe, Wasmtime CVE-2022-39393, seL4 register leaks.

**Open.** No test writes a pattern as one tenant and looks for it as
the next. It only matters once a proc id or its memory is reused, so it
travels with PM-111 (harness block PM-126).

## 6. Validator differs from executor

*Examples:* eBPF verifier bugs, Cranelift CVE-2023-26489.

**Open.** Nothing compares what the validator accepts with what
executes. The `fuzz_wasm_validator` target only checks that
`Module::new` does not panic, and it is run by hand. There is no
differential test between wasmi and the AOT engine yet (it is milestone
M0 of [`aot-build-plan.md`](aot-build-plan.md)); it has to exist before
the AOT engine runs tenant code on the board.

## 7. Races and double fetch

*Examples:* Dirty COW CVE-2016-5195, Bochspwn, Wang et al. (USENIX
Security 2017).

Wari runs on one hart with a cooperative scheduler, so a U-mode
process or a wasm module cannot change memory while the kernel is
serving its call. The one agent that does run concurrently is a DMA
device. A read-through audit of every validate-then-use site (kernel
and drivers, 2026-12-31) found:

**Safe because the value is copied before it is checked:** the U-mode
IPC buffer, the SQ/CQ rings, `fd_write` iovecs, IPC message words,
module load (signature, manifest and compile use one kernel slice),
and the descriptor status words and lengths in the GMAC and VirtIO
drivers.

**Fixed:** a VirtIO descriptor re-aimed twice could be read as the
first address with the last length, outside the driver's memory. The
kernel now bounds every address a descriptor has named together with
every length it has named since the claim (`DescExtent`, tested in
`wari-validate` and on the real driver by `dma_escape.rs`). The zeroed
descriptor left by the claim is not counted: a torn read could still
pair address 0 with a first length, which on QEMU is not RAM but is low
MMIO space.
It needed a malicious signed driver and a device read straddling two
host calls.

**Open:**

- DMA addresses are formed from the driver's linear memory and used
  later. That is sound only while the memory never moves: the drivers
  contain no `memory.grow`, nothing forbids one, and today's heap does
  not free large blocks. An allocator that does must deny Tier-2
  growth first.
- The VirtIO driver reads the used ring without a read barrier and
  `used.idx` without `volatile` on the receive side (QEMU only).
- On the GMAC we assume the engine reads a 16-byte descriptor
  coherently (INV-25); not verified on silicon.

## 8. Side channels

*Examples:* Meltdown, Spectre, seL4 time protection.

**Out of scope.** Tenants share one hart and its caches and predictors,
and nothing is flushed or partitioned between them. seL4 treats time
protection as separate work for the same reason. Do not place mutually
hostile tenants with secrets on one Wari board and expect
confidentiality against timing.

## 9. Missing authentication, confused deputy

*Examples:* QNX `qconn`, Thunderclap (DMA).

**Covered by:** signed Tier-2 modules (INV-13), `signing_key_custody.rs`,
`ipc_badge_forgery.rs`,
`signature_tamper.rs`, the `wari-sign` hostile-envelope tests,
`dma_escape.rs`. `no_physical_base.rs` (it inspects the signed
artifacts) and `tier2_no_reentry.rs` (a source review of one host-side
rule) are checks, not runtime attacks.

**Open:** there is no IOMMU on this board; DMA safety rests on the
kernel owning the descriptor addresses. The `dev-keys` feature accepts
a key whose secret is public: it must never ship.

## 10. Unverified trusted base

*Examples:* the assumptions of the seL4 proofs.

**Out of scope for testing, partly.** OpenSBI, U-Boot, the silicon and
`wasmi` are trusted. `trap.S` and the boot path are covered by boot
smoke tests only. `wari-cap` carries Kani harnesses; nothing else is
formally verified.

## 11. Weak randomness

*Examples:* predictable TCP ISN (CVE-2020-27213), weak PRNG seeding.

**Open.** `drivers/net` never sets smoltcp's `random_seed`, so it is 0
on every boot and the sequence of TCP initial sequence numbers repeats
(PM-136).
`tcp_isn.rs` pins it: two boots answer with the same ISN. An off-path
attacker who knows the source can inject segments blind (RFC 6528 is
the requirement). The kernel has no entropy source to hand the driver:
the U74 has no Zkr `seed` CSR, and the JH7110 has a hardware TRNG with
no Wari driver yet.

## 12. Weak mitigations

*Examples:* "Dissecting QNX" (Wetzels and Abbasi, 2018).

**In place:** kernel text is mapped read-execute, rodata read-only,
data, stack and heaps read-write (`kernel/src/mem/kvm.rs`); U-mode
isolation tests (`umode_cross_space.rs`, `umode_kernel_read.rs`).

**Open:** the boot stack has no guard page. It grows down into the page
allocator's pool in the same 1 MiB region (`kernel/linker*.ld`), so an
overflow would overwrite allocated pages silently instead of faulting
(PM-137).

**Missing:** no test asserts W^X over the live page table.
