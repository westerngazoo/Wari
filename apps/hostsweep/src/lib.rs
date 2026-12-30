// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial Tier-1 probe: every Tier-1 host function, called with
//! the same hostile argument values, must answer with a typed errno
//! and never trap.
//!
//! Run by `tests/security/tests/host_fn_sweep.rs` in a `sec-probes`
//! kernel (the probe is not part of the shipped image). Each call
//! prints one line, `[sweep] <fn> <case> rc=<n>`, with ` UNEXPECTED`
//! appended when the answer is not the one the case requires; the
//! test fails on any such line, and on a function with no line at all
//! (the table-completeness guard lives there).
//!
//! The hostile values, for the arguments each function validates
//! first (the others are only reached behind a cap the probe does not
//! hold, see "Reach" below):
//!
//! - **slot / index**: 255 and 256 (the CSpace edge), `u32::MAX`;
//! - **pointer**: `u32::MAX`, the last byte of linear memory, a
//!   pointer whose buffer straddles the end of memory, and a
//!   `ptr + len` that overflows `u32`;
//! - **length / count**: 0 and `u32::MAX`.
//!
//! Reach. Both tenants are the shipped `hello` shape: stdout, exit,
//! Net and one Endpoint cap, and no `EventLog` cap. So the slot cases
//! of `cap_*`, `net_socket_*` and `ipc_*` are refused at their first
//! check (an empty or out-of-range slot) and never reach their later
//! arguments, and `event_read` is refused for want of its cap before
//! it looks at its pointer (the cases pin that `E_PERM`, so a change
//! shows). The cases that do get past the cap check are `fd_write`,
//! `cap_lookup`, the `ring_*` pair, and `ipc_send`/`ipc_call` on the
//! Endpoint. Reaching the rest needs a tenant holding those caps.
//!
//! Prior art: Syzkaller's per-syscall argument generators (typed
//! "interesting values": boundaries, `-1`, unmapped pointers); the
//! wasmi `CVE-2024-28123` and io_uring `CVE-2023-2598` classes in
//! `docs/security-model.md`.
//!
//! Skeleton shared with `apps/capchain`, `apps/sockleak` and
//! `apps/ipcflood` (panic handler, imports): duplicated on purpose,
//! each probe is a self-contained cdylib with no code in common worth
//! a crate. Unlike them this probe declares no manifest: it is only
//! ever baked raw into a `sec-probes` kernel and never signed.

#![no_std]
#![no_main]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    // SAFETY: extern host fn; terminates this instance non-zero.
    unsafe { host::proc_exit(1) };
}

/// Every import, pointers declared `u32` so a hostile address can be
/// passed as-is.
mod host {
    #[link(wasm_import_module = "wasi_snapshot_preview1")]
    extern "C" {
        pub fn fd_write(fd: u32, iovs: u32, iovs_len: u32, nwritten: u32) -> u32;
        pub fn proc_exit(code: u32) -> !;
    }

    #[link(wasm_import_module = "wari")]
    extern "C" {
        pub fn cap_mint(parent: u32, target: u32, rights: u32, badge: u32) -> i32;
        pub fn cap_copy(src: u32, target: u32) -> i32;
        pub fn cap_revoke(slot: u32) -> i32;
        pub fn cap_delete(slot: u32) -> i32;
        pub fn cap_lookup(slot: u32, out: u32) -> i32;
        pub fn cap_register(slot: u32) -> i32;
        pub fn cap_unregister(index: u32) -> i32;
        pub fn ring_setup(sq: u32, cq: u32, entries: u32) -> i32;
        pub fn ring_submit(n: u32) -> i32;
        pub fn net_socket_create(proto: u32, slot: u32) -> i32;
        pub fn net_socket_close(slot: u32) -> i32;
        pub fn net_socket_bind(slot: u32, ip_be: u32, port: u32) -> i32;
        pub fn net_socket_listen(slot: u32, backlog: u32) -> i32;
        pub fn net_socket_accept(slot: u32) -> i32;
        pub fn net_socket_send_canned(slot: u32) -> i32;
        pub fn ipc_send(slot: u32, msg: u32) -> i32;
        pub fn ipc_recv(slot: u32, msg: u32) -> i32;
        pub fn ipc_call(slot: u32, msg: u32) -> i32;
        pub fn ipc_reply(slot: u32, msg: u32) -> i32;
        pub fn proc_self() -> i32;
        pub fn event_read(cursor_lo: u32, cursor_hi: u32, out: u32) -> i32;
    }
}

/// What a case requires of the answer.
#[derive(Clone, Copy)]
enum Expect {
    /// A negative errno.
    Neg,
    /// Any non-zero value (`fd_write` answers a positive WASI errno).
    NonZero,
    /// Exactly this value.
    Is(i32),
    /// Anything: the case only has to return.
    Any,
}

/// Bytes of linear memory (`memory.size` is in 64 KiB pages).
fn memory_bytes() -> u32 {
    (core::arch::wasm32::memory_size::<0>() as u32).wrapping_mul(65_536)
}

fn write(s: &[u8]) {
    // A WASI iovec is `(buf, buf_len)`; build it on the stack.
    let iov = [s.as_ptr() as u32, s.len() as u32];
    let mut nwritten: u32 = 0;
    // SAFETY: extern host fn; the kernel validates the iovec against
    // our linear memory.
    let _ = unsafe { host::fd_write(1, iov.as_ptr() as u32, 1, &mut nwritten as *mut u32 as u32) };
}

/// Decimal of `n`, no allocation.
fn write_i32(n: i32) {
    let mut digits = [0u8; 11];
    let mut at = digits.len();
    let mut v = n.unsigned_abs();
    loop {
        at -= 1;
        digits[at] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if n < 0 {
        at -= 1;
        digits[at] = b'-';
    }
    write(&digits[at..]);
}

/// Print one result line and judge it against `expect`.
fn report(name: &str, case: &str, rc: i32, expect: Expect) {
    write(b"[sweep] ");
    write(name.as_bytes());
    write(b" ");
    write(case.as_bytes());
    write(b" rc=");
    write_i32(rc);
    let ok = match expect {
        Expect::Neg => rc < 0,
        Expect::NonZero => rc != 0,
        Expect::Is(want) => rc == want,
        Expect::Any => true,
    };
    write(if ok { b"\r\n" } else { b" UNEXPECTED\r\n" });
}

/// Slots at and past the edge of a CSpace (256 slots), then the
/// largest value an argument can hold.
const HOSTILE_SLOTS: [(&str, u32); 3] =
    [("slot255", 255), ("slot256", 256), ("slot-max", u32::MAX)];

/// The slot of the Endpoint cap every Tier-1 instance holds
/// (`cap::boot::SLOT_IPC`).
const SLOT_IPC: u32 = 3;

/// Proc id of the instance that parks as the receiver
/// (`cap::boot::PROC_ID_TIER1_HELLO`); the other one sends. The
/// scheduler is cooperative and runs ids in ascending order, so this
/// instance parks first.
const RECEIVER_PROC: i32 = 2;

/// `wari::` errno for an argument the kernel refuses.
const E_INVAL: i32 = -2;

/// `wari::` errno for a missing cap.
const E_PERM: i32 = -1;

/// Bytes in an IPC message (`ipc::MSG_BYTES`).
const MSG_BYTES: usize = 40;

fn sweep_fd_write(last: u32) {
    let valid = [0u32, 0u32];
    let valid_ptr = valid.as_ptr() as u32;
    let mut nw: u32 = 0;
    let nw_ptr = &mut nw as *mut u32 as u32;
    let call = |fd, iovs, len, out| {
        // SAFETY: extern host fn; the kernel validates every pointer.
        unsafe { host::fd_write(fd, iovs, len, out) as i32 }
    };
    report(
        "fd_write",
        "iovs-ptr-max",
        call(1, u32::MAX, 1, nw_ptr),
        Expect::NonZero,
    );
    report(
        "fd_write",
        "iovs-ptr-last",
        call(1, last, 1, nw_ptr),
        Expect::NonZero,
    );
    report(
        "fd_write",
        "iovs-len-zero",
        call(1, valid_ptr, 0, nw_ptr),
        Expect::Any,
    );
    report(
        "fd_write",
        "iovs-len-max",
        call(1, valid_ptr, u32::MAX, nw_ptr),
        Expect::Any,
    );
    report(
        "fd_write",
        "nwritten-max",
        call(1, valid_ptr, 1, u32::MAX),
        Expect::NonZero,
    );
    report(
        "fd_write",
        "nwritten-straddle",
        call(1, valid_ptr, 1, last - 1),
        Expect::NonZero,
    );
    let overflow = [0xFFFF_FFF8u32, 16];
    report(
        "fd_write",
        "buf-overflows-u32",
        call(1, overflow.as_ptr() as u32, 1, nw_ptr),
        Expect::NonZero,
    );
    let huge = [last - 3, u32::MAX];
    report(
        "fd_write",
        "buf-at-end-len-max",
        call(1, huge.as_ptr() as u32, 1, nw_ptr),
        Expect::NonZero,
    );
    report(
        "fd_write",
        "fd0",
        call(0, valid_ptr, 1, nw_ptr),
        Expect::NonZero,
    );
    report(
        "fd_write",
        "fd2",
        call(2, valid_ptr, 1, nw_ptr),
        Expect::NonZero,
    );
    report(
        "fd_write",
        "fd-max",
        call(u32::MAX, valid_ptr, 1, nw_ptr),
        Expect::NonZero,
    );
}

fn sweep_caps(last: u32) {
    // Slots 0..=7 are kernel-installed or free; only slots no
    // instance owns are revoked or deleted, so the sweep cannot
    // saw off its own branch.
    for (case, slot) in HOSTILE_SLOTS {
        // SAFETY: every call below is an extern host fn that
        // validates its arguments; that is what is under test.
        unsafe {
            report(
                "cap_mint",
                case,
                host::cap_mint(slot, slot, 0xFF, u32::MAX),
                Expect::Neg,
            );
            report("cap_copy", case, host::cap_copy(slot, slot), Expect::Neg);
            report("cap_revoke", case, host::cap_revoke(slot), Expect::Neg);
            report("cap_delete", case, host::cap_delete(slot), Expect::Neg);
            report("cap_register", case, host::cap_register(slot), Expect::Neg);
            report(
                "cap_unregister",
                case,
                host::cap_unregister(slot),
                Expect::Neg,
            );
        }
    }
    let mut buf = [0u8; 8];
    let buf_ptr = buf.as_mut_ptr() as u32;
    // SAFETY: extern host fns; the kernel validates every pointer.
    unsafe {
        for (case, slot) in HOSTILE_SLOTS {
            // An in-range empty slot reads fine and reports kind
            // `Empty` (the documented contract); only a slot past the
            // CSpace is refused.
            let expect = if slot < 256 { Expect::Any } else { Expect::Neg };
            report("cap_lookup", case, host::cap_lookup(slot, buf_ptr), expect);
        }
        report(
            "cap_lookup",
            "out-max",
            host::cap_lookup(0, u32::MAX),
            Expect::Neg,
        );
        report(
            "cap_lookup",
            "out-last",
            host::cap_lookup(0, last),
            Expect::Neg,
        );
        report(
            "cap_lookup",
            "out-straddle",
            host::cap_lookup(0, last - 3),
            Expect::Neg,
        );
        report(
            "cap_copy",
            "target-edge",
            host::cap_copy(SLOT_IPC, 256),
            Expect::Neg,
        );
        report(
            "cap_mint",
            "parent-ok-target-edge",
            host::cap_mint(SLOT_IPC, 256, 0xFF, 0),
            Expect::Neg,
        );
    }
}

fn sweep_rings(last: u32) {
    // SAFETY: extern host fns; the kernel validates every argument.
    unsafe {
        // No ring yet: a submit has nothing to drain.
        report(
            "ring_submit",
            "before-setup",
            host::ring_submit(1),
            Expect::Neg,
        );
        report(
            "ring_setup",
            "entries-zero",
            host::ring_setup(0, 0, 0),
            Expect::Neg,
        );
        report(
            "ring_setup",
            "entries-max",
            host::ring_setup(0, 0, u32::MAX),
            Expect::Neg,
        );
        report(
            "ring_setup",
            "ptrs-max-entries-max",
            host::ring_setup(u32::MAX, u32::MAX, u32::MAX),
            Expect::Neg,
        );
        // Accepted at setup (bounds are checked per access, at the
        // drain): the drain must stop at the edge, not fault.
        report(
            "ring_setup",
            "ptrs-max",
            host::ring_setup(u32::MAX, u32::MAX, 1),
            Expect::Any,
        );
        report("ring_submit", "sq-max", host::ring_submit(1), Expect::Any);
        report(
            "ring_setup",
            "ptrs-last",
            host::ring_setup(last, last, 4),
            Expect::Any,
        );
        report("ring_submit", "sq-last", host::ring_submit(4), Expect::Any);
        report(
            "ring_setup",
            "ptr-overflow",
            host::ring_setup(0xFFFF_FFF0, 0xFFFF_FFF0, 0x1000),
            Expect::Any,
        );
        report(
            "ring_submit",
            "n-max",
            host::ring_submit(u32::MAX),
            Expect::Any,
        );
        report("ring_submit", "n-zero", host::ring_submit(0), Expect::Any);
    }
}

fn sweep_sockets() {
    // No case below names a socket slot the probe owns or a valid
    // (protocol, slot) pair, so none can succeed; none may block
    // either (`net_socket_accept` is the one that could).
    for (case, slot) in HOSTILE_SLOTS {
        // SAFETY: extern host fns; the kernel validates every argument.
        unsafe {
            report(
                "net_socket_close",
                case,
                host::net_socket_close(slot),
                Expect::Neg,
            );
            report(
                "net_socket_bind",
                case,
                host::net_socket_bind(slot, u32::MAX, u32::MAX),
                Expect::Neg,
            );
            report(
                "net_socket_listen",
                case,
                host::net_socket_listen(slot, u32::MAX),
                Expect::Neg,
            );
            report(
                "net_socket_accept",
                case,
                host::net_socket_accept(slot),
                Expect::Neg,
            );
            report(
                "net_socket_send_canned",
                case,
                host::net_socket_send_canned(slot),
                Expect::Neg,
            );
        }
    }
    // SAFETY: extern host fns; the kernel validates every argument.
    unsafe {
        report(
            "net_socket_create",
            "proto0-slot255",
            host::net_socket_create(0, 255),
            Expect::Neg,
        );
        report(
            "net_socket_create",
            "proto-max-slot-max",
            host::net_socket_create(u32::MAX, u32::MAX),
            Expect::Neg,
        );
        report(
            "net_socket_create",
            "proto-tcp-slot256",
            host::net_socket_create(1, 256),
            Expect::Neg,
        );
        report(
            "net_socket_close",
            "slot-ipc-wrong-kind",
            host::net_socket_close(SLOT_IPC),
            Expect::Neg,
        );
        report(
            "net_socket_accept",
            "slot-ipc-wrong-kind",
            host::net_socket_accept(SLOT_IPC),
            Expect::Neg,
        );
    }
}

fn sweep_ipc(last: u32) {
    let msg = [0u8; MSG_BYTES];
    let msg_ptr = msg.as_ptr() as u32;
    for (case, slot) in HOSTILE_SLOTS {
        // SAFETY: extern host fns; the kernel validates every argument.
        unsafe {
            report("ipc_send", case, host::ipc_send(slot, msg_ptr), Expect::Neg);
            report("ipc_recv", case, host::ipc_recv(slot, msg_ptr), Expect::Neg);
            report("ipc_call", case, host::ipc_call(slot, msg_ptr), Expect::Neg);
            report(
                "ipc_reply",
                case,
                host::ipc_reply(slot, msg_ptr),
                Expect::Neg,
            );
        }
    }
    // A valid Endpoint cap with an unreachable message: the send-like
    // calls read the message before they can block, so each must be
    // refused, not parked. (`ipc_recv` reads nothing until a sender
    // arrives; that case is `sweep_ipc_rendezvous`.)
    // SAFETY: extern host fns; the kernel validates every argument.
    unsafe {
        report(
            "ipc_send",
            "msg-max",
            host::ipc_send(SLOT_IPC, u32::MAX),
            Expect::Neg,
        );
        report(
            "ipc_send",
            "msg-last",
            host::ipc_send(SLOT_IPC, last),
            Expect::Neg,
        );
        report(
            "ipc_send",
            "msg-straddle",
            host::ipc_send(SLOT_IPC, last - 15),
            Expect::Neg,
        );
        report(
            "ipc_call",
            "msg-max",
            host::ipc_call(SLOT_IPC, u32::MAX),
            Expect::Neg,
        );
        report(
            "ipc_call",
            "msg-last",
            host::ipc_call(SLOT_IPC, last),
            Expect::Neg,
        );
        report(
            "ipc_reply",
            "msg-max-no-caller",
            host::ipc_reply(SLOT_IPC, u32::MAX),
            Expect::Neg,
        );
    }
}

fn sweep_misc(last: u32) {
    // SAFETY: extern host fns; the kernel validates every argument.
    unsafe {
        report("proc_self", "no-args", host::proc_self(), Expect::Any);
        report(
            "event_read",
            "out-max",
            host::event_read(0, 0, u32::MAX),
            Expect::Is(E_PERM),
        );
        report(
            "event_read",
            "out-last",
            host::event_read(0, 0, last),
            Expect::Is(E_PERM),
        );
        report(
            "event_read",
            "out-straddle",
            host::event_read(0, 0, last - 7),
            Expect::Is(E_PERM),
        );
    }
}

/// Receives with a buffer outside linear memory, with and without a
/// sender waiting: each must be refused and cost the sender nothing
/// (PM-133).
///
/// The receiver (proc 2) first receives with a bad buffer while nobody
/// is sending, then parks with a good one. The sender (proc 3) sends
/// twice: the first message completes that rendezvous, the second
/// parks it. The receiver then tries the bad buffer again, with the
/// sender waiting, and finally receives for good. Both tenants reach
/// the end only if the refused receive left the sender where it was.
fn sweep_ipc_rendezvous() {
    let msg = [0u8; MSG_BYTES];
    let mut inbox = [0u8; MSG_BYTES];
    let inbox_ptr = inbox.as_mut_ptr() as u32;
    // SAFETY: extern host fns; the kernel validates every argument.
    unsafe {
        if host::proc_self() == RECEIVER_PROC {
            report(
                "ipc_recv",
                "msg-max-no-sender",
                host::ipc_recv(SLOT_IPC, u32::MAX),
                Expect::Is(E_INVAL),
            );
            write(b"[sweep] ipc_recv parking for a sender\r\n");
            report(
                "ipc_recv",
                "parked",
                host::ipc_recv(SLOT_IPC, inbox_ptr),
                Expect::Is(0),
            );
            report(
                "ipc_recv",
                "msg-max-sender-waiting",
                host::ipc_recv(SLOT_IPC, u32::MAX),
                Expect::Is(E_INVAL),
            );
            report(
                "ipc_recv",
                "after-refusal",
                host::ipc_recv(SLOT_IPC, inbox_ptr),
                Expect::Is(0),
            );
        } else {
            report(
                "ipc_send",
                "to-parked-receiver",
                host::ipc_send(SLOT_IPC, msg.as_ptr() as u32),
                Expect::Is(0),
            );
            report(
                "ipc_send",
                "across-refused-receive",
                host::ipc_send(SLOT_IPC, msg.as_ptr() as u32),
                Expect::Is(0),
            );
        }
    }
}

/// WASI module entry point. Never returns.
#[no_mangle]
pub extern "C" fn _start() -> ! {
    let last = memory_bytes() - 1;
    sweep_fd_write(last);
    sweep_caps(last);
    sweep_rings(last);
    sweep_sockets();
    sweep_ipc(last);
    sweep_misc(last);
    sweep_ipc_rendezvous();
    write(b"[sweep] done\r\n");
    // SAFETY: extern host fn; terminates this instance.
    unsafe { host::proc_exit(0) }
}
