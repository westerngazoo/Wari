// SPDX-License-Identifier: AGPL-3.0-only
//! Shared QEMU runner for the Phase-0 adversarial security tests.
//!
//! Each test boots the same kernel ELF under `qemu-system-riscv64`,
//! captures UART output for a deterministic wall-clock budget, and
//! returns the captured text. Per-test assertions live in the
//! `tests/<testname>.rs` files.
//!
//! ## Why a shared lib (not duplicate per test)
//!
//! Each adversarial test runs the same QEMU command shape; only the
//! per-run kernel build / blob varies. Pulling the spawn loop into one
//! `boot_kernel_capture` function keeps every per-test file under 80
//! lines and focused on its assertion.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Path (workspace-relative) of the kernel ELF built by `make build`.
pub const KERNEL_ELF_REL: &str = "target/riscv64gc-unknown-none-elf/release/wari";

/// Default wall-clock cap on a QEMU run. Adversarial tests deliberately
/// short-circuit kernel boot (panic absence, exit detection) so a full
/// driver-load + Tier-1 run easily fits in 8 seconds.
pub const DEFAULT_WALLCLOCK: Duration = Duration::from_secs(8);

/// Locate the workspace root from the test crate's `CARGO_MANIFEST_DIR`.
///
/// `tests/security/Cargo.toml` sits at `<root>/tests/security/`, so
/// pop two levels.
pub fn workspace_root() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p
}

/// Boot the kernel under QEMU and capture UART output until the
/// wall-clock budget elapses.
///
/// # Contract
///
/// - Precondition: `make build` has produced the kernel ELF at
///   `KERNEL_ELF_REL`. The test asserts existence with a clear hint.
/// - Returns the captured stdout as a `String`. Non-UTF-8 bytes are
///   replaced (`String::from_utf8_lossy`).
/// - The QEMU child is killed at the end of the budget — no
///   indefinite hangs.
pub fn boot_kernel_capture(wallclock: Duration) -> String {
    boot_capture(&default_kernel(), wallclock, &[])
}

/// [`boot_kernel_capture`] for a kernel ELF other than the one
/// `make build` produces — a test that needs its own kernel variant
/// builds it elsewhere and boots it through here.
///
/// # Panics
///
/// If `kernel` does not exist or QEMU cannot be spawned.
pub fn boot_kernel_capture_at(kernel: &Path, wallclock: Duration) -> String {
    boot_capture(kernel, wallclock, &[])
}

/// Features of the security-probe kernel: `make build`'s (QEMU,
/// dev-signed drivers) plus `sec-probes`.
const PROBE_KERNEL_FEATURES: &str = "qemu,dev-keys,sec-probes";

/// Serializes probe-kernel builds inside one test binary: every probe
/// compiles into the same target directory and the ELF is copied out
/// before the next build replaces it. Across test binaries nothing
/// serializes the copy; `cargo test` runs them one at a time, which is
/// how `make test-security` runs this crate.
static PROBE_BUILD: Mutex<()> = Mutex::new(());

/// Build a kernel whose two demo tenant slots run `wasm` and nothing
/// else, boot it under QEMU and capture its UART output.
///
/// The kernel is the `sec-probes` variant (`kernel/Cargo.toml`): the
/// probe gets the demo tenants' proc ids (2 and 3) and their caps
/// (stdout, exit, a Net cap, one shared Endpoint), no other tenant is
/// registered, and the kernel heap cursor is printed before and after
/// the probes run ([`markers::heap_cursor`]). It is built into
/// `target/sec-probes/`, leaving the shared ELF untouched, the same
/// way `signing_key_custody.rs` builds its production-keyed kernel.
///
/// `name` keys the probe's files under `target/sec-probes/probes/`;
/// use one name per distinct `wasm`.
///
/// # Contract
///
/// - Precondition: `make build` has staged the signed drivers the
///   kernel embeds.
/// - Returns the captured UART text, as [`boot_kernel_capture`] does.
///
/// # Panics
///
/// If the probe file cannot be written, the kernel does not build, or
/// QEMU cannot be spawned.
pub fn boot_probe_kernel(name: &str, wasm: &[u8], wallclock: Duration) -> String {
    let root = workspace_root();
    let target_dir = root.join("target/sec-probes");
    let probes = target_dir.join("probes");
    std::fs::create_dir_all(&probes).expect("cannot create the probe directory");
    let wasm_path = probes.join(format!("{name}.wasm"));
    let elf_path = probes.join(format!("{name}.elf"));

    {
        // A test that panicked while building leaves nothing half
        // done that the next build would trust; take the lock anyway.
        let _building = PROBE_BUILD.lock().unwrap_or_else(|e| e.into_inner());
        std::fs::write(&wasm_path, wasm).expect("cannot write the probe wasm");
        let built = Command::new("cargo")
            .current_dir(root.join("kernel"))
            .args(["build", "--release", "--no-default-features"])
            .args(["--features", PROBE_KERNEL_FEATURES])
            .arg("--target-dir")
            .arg(&target_dir)
            .env("WARI_SEC_PROBE_WASM", &wasm_path)
            .status()
            .expect("failed to spawn cargo");
        assert!(built.success(), "probe kernel `{name}` did not build");
        std::fs::copy(
            target_dir.join("riscv64gc-unknown-none-elf/release/wari"),
            &elf_path,
        )
        .expect("cannot copy the probe kernel ELF");
    }
    boot_capture(&elf_path, wallclock, &[])
}

/// Build the Tier-1 probe crate `apps/<name>` for wasm and return its
/// bytes, ready for [`boot_probe_kernel`].
///
/// For probes written in Rust that are not part of the shipped image,
/// so `scripts/build.sh` does not build them.
///
/// # Panics
///
/// If the crate does not build or its output cannot be read.
pub fn build_probe_app(name: &str) -> Vec<u8> {
    let root = workspace_root();
    let built = Command::new("cargo")
        .current_dir(root.join("apps").join(name))
        .args(["build", "--release"])
        .status()
        .expect("failed to spawn cargo");
    assert!(built.success(), "probe app `{name}` did not build");
    let wasm = root.join(format!(
        "target/wasm32-unknown-unknown/release/wari_{name}.wasm"
    ));
    std::fs::read(&wasm).unwrap_or_else(|e| panic!("cannot read {wasm:?}: {e}"))
}

/// A module of 66 bytes that recurses until the engine stops it:
///
/// ```wat
/// (module
///   (func $f (param i32) (local i64 × locals)
///     (if (i32.eqz (local.get 0)) (then return))
///     (call $f (i32.sub (local.get 0) (i32.const 1))))
///   (func (export "_start") (call $f (i32.const depth))))
/// ```
///
/// Hand-assembled, so the harness needs no WAT parser, and Rust
/// compiled to wasm could not express it: it keeps large frames in
/// linear memory, not in wasm locals.
///
/// # Panics
///
/// Never; `locals` above the engine's limit yields a module the engine
/// rejects, which is the caller's to observe.
///
/// ```
/// let bomb = wari_security_tests::recursion_bomb(500, 2_000);
/// assert_eq!(&bomb[..4], b"\0asm");
/// assert_eq!(bomb.len(), 66);
/// ```
pub fn recursion_bomb(locals: u32, depth: i32) -> Vec<u8> {
    let mut f = vec![0x01]; // one group of locals
    leb(locals, &mut f);
    f.extend([
        0x7e, // i64
        0x20, 0x00, 0x45, 0x04, 0x40, 0x0f, 0x0b, // if (local 0 == 0) return
        0x20, 0x00, 0x41, 0x01, 0x6b, 0x10, 0x00, 0x0b, // call f(local 0 - 1)
    ]);
    let mut start = vec![0x00, 0x41]; // no locals; i32.const
    sleb(depth, &mut start);
    start.extend([0x10, 0x00, 0x0b]); // call f

    let mut code = vec![0x02];
    for body in [&f, &start] {
        leb(body.len() as u32, &mut code);
        code.extend(body);
    }
    let mut module = vec![
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic, version
        0x01, 0x08, 0x02, 0x60, 0x01, 0x7f, 0x00, 0x60, 0x00, 0x00, // types
        0x03, 0x03, 0x02, 0x00, 0x01, // funcs
        0x07, 0x0a, 0x01, 0x06, b'_', b's', b't', b'a', b'r', b't', 0x00, 0x01, // export
        0x0a, // code section
    ];
    leb(code.len() as u32, &mut module);
    module.extend(code);
    module
}

/// Unsigned LEB128.
fn leb(mut v: u32, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Signed LEB128.
fn sleb(mut v: i32, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        let sign_clear = byte & 0x40 == 0;
        if (v == 0 && sign_clear) || (v == -1 && !sign_clear) {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn default_kernel() -> PathBuf {
    workspace_root().join(KERNEL_ELF_REL)
}

/// QEMU device arguments that give the guest a VirtIO-net NIC on the
/// same subnet `make run` uses (`Makefile` `QEMU_ARGS`), minus the
/// host port forward so parallel test binaries never contend for a
/// host port ([`boot_kernel_http_get`] adds one, on a free port). Without a NIC the Tier-2 net driver's VirtIO init fails
/// at the magic-value read and nothing past it runs.
const NET_DEVICE_ARGS: &[&str] = &[
    "-global",
    "virtio-mmio.force-legacy=false",
    "-netdev",
    "user,id=net0,net=192.168.50.0/24,host=192.168.50.2",
    "-device",
    "virtio-net-device,netdev=net0",
];

/// [`boot_kernel_capture`] with a VirtIO-net device attached, for
/// tests whose property lives in the net driver's init path.
pub fn boot_kernel_capture_with_net(wallclock: Duration) -> String {
    boot_capture(&default_kernel(), wallclock, NET_DEVICE_ARGS)
}

/// Boot the kernel with a VirtIO-net NIC whose traffic is recorded,
/// poke the guest from the host so traffic exists, and return the
/// UART text together with the capture (pcap bytes).
///
/// QEMU forwards a free host TCP port to the demo's port in the
/// guest and dumps every frame on the virtual wire to a file
/// (`-object filter-dump`). `after`, into the run, a host-side TCP
/// connect to that port makes QEMU's user-mode stack ARP for the
/// guest: a frame the guest must **receive** and answer, i.e. one
/// trip through its RX DMA path and one through its TX DMA path.
///
/// # Panics
///
/// If the kernel ELF is missing, QEMU cannot be spawned, or no host
/// port can be reserved.
pub fn boot_kernel_capture_wire(wallclock: Duration, after: Duration) -> (String, Vec<u8>) {
    // Reserve a free port, then release it for QEMU to bind. Another
    // process could take it in between; the run would then fail
    // loudly (QEMU exits), not pass falsely.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("no free host port")
        .port();
    let pcap = std::env::temp_dir().join(format!("wari-wire-{}-{port}.pcap", std::process::id()));
    let _ = std::fs::remove_file(&pcap);

    let netdev =
        format!("user,id=net0,net=192.168.50.0/24,host=192.168.50.2,hostfwd=tcp:127.0.0.1:{port}-192.168.50.10:7000");
    let dump = format!("filter-dump,id=f0,netdev=net0,file={}", pcap.display());
    let args = [
        "-global",
        "virtio-mmio.force-legacy=false",
        "-netdev",
        &netdev,
        "-device",
        "virtio-net-device,netdev=net0",
        "-object",
        &dump,
    ];

    let poke = thread::spawn(move || {
        thread::sleep(after);
        // The connect itself may time out (the guest's TCP answer is
        // not what this harness measures); the ARP exchange it
        // triggers is.
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let _ = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2));
    });
    let text = boot_capture(&default_kernel(), wallclock, &args);
    let _ = poke.join();

    let wire = std::fs::read(&pcap).unwrap_or_default();
    let _ = std::fs::remove_file(&pcap);
    (text, wire)
}

/// Ethernet frames of a classic pcap capture (the format QEMU's
/// `filter-dump` writes), in order. Truncated or foreign input yields
/// the frames read so far, never a panic.
///
/// ```
/// use wari_security_tests::pcap_frames;
/// // 24-byte global header (little-endian magic), then one record
/// // with a 4-byte frame.
/// let mut cap = vec![0xd4, 0xc3, 0xb2, 0xa1];
/// cap.extend_from_slice(&[0; 20]);
/// cap.extend_from_slice(&[0; 8]);                 // timestamp
/// cap.extend_from_slice(&4u32.to_le_bytes());     // captured length
/// cap.extend_from_slice(&4u32.to_le_bytes());     // original length
/// cap.extend_from_slice(&[1, 2, 3, 4]);
/// assert_eq!(pcap_frames(&cap), vec![&[1u8, 2, 3, 4][..]]);
/// assert!(pcap_frames(&[0; 10]).is_empty());      // not a capture
/// ```
pub fn pcap_frames(cap: &[u8]) -> Vec<&[u8]> {
    const GLOBAL_HEADER: usize = 24;
    const RECORD_HEADER: usize = 16;
    let mut frames = Vec::new();
    let Some(magic) = cap.get(0..4) else {
        return frames;
    };
    let little_endian = match magic {
        [0xd4, 0xc3, 0xb2, 0xa1] => true,
        [0xa1, 0xb2, 0xc3, 0xd4] => false,
        _ => return frames,
    };
    let mut at = GLOBAL_HEADER;
    while let Some(len_bytes) = cap.get(at + 8..at + 12) {
        let raw = [len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]];
        let len = if little_endian {
            u32::from_le_bytes(raw)
        } else {
            u32::from_be_bytes(raw)
        } as usize;
        let start = at + RECORD_HEADER;
        let Some(frame) = cap.get(start..start + len) else {
            break;
        };
        frames.push(frame);
        at = start + len;
    }
    frames
}

/// Guest TCP port the Tier-1 HTTP demo listens on (`apps/hello`).
const GUEST_HTTP_PORT: u16 = 7000;

use markers::{ACCEPT_WINDOW_OPEN, HTTP_SERVED};

/// Boot the kernel with a VirtIO-net NIC whose guest port 7000 is
/// forwarded to a free host port, wait for the HTTP demo's accept
/// window, send one `GET /` over real TCP, and return the UART text
/// and whatever bytes the guest answered.
///
/// This is the only test path that drives a full TCP exchange through
/// the VirtIO RX *and* TX queues: the three-way handshake, a request,
/// a response and the close.
///
/// # Contract
///
/// - Precondition: as [`boot_kernel_capture`].
/// - Returns `(uart, response)`. `response` is empty if the window
///   never opened within `wallclock`, the connect failed, or the guest
///   sent nothing; the caller asserts on it. After a reply the UART is
///   captured until the tenant reports serving it (or `wallclock`).
/// - The free port is taken by binding port 0 and releasing it just
///   before QEMU binds it, so another process could in principle take
///   it in between; a test that then fails to connect says so.
/// - The QEMU child is always killed before returning.
///
/// # Panics
///
/// If the kernel ELF is missing or QEMU cannot be spawned.
pub fn boot_kernel_http_get(wallclock: Duration) -> (String, String) {
    let kernel = default_kernel();
    assert!(
        kernel.exists(),
        "kernel ELF not found at {:?}. Run `make build` first.",
        kernel,
    );
    let host_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|l| l.local_addr())
        .expect("no free host port")
        .port();
    let netdev = format!(
        "user,id=net0,net=192.168.50.0/24,host=192.168.50.2,\
         hostfwd=tcp:127.0.0.1:{host_port}-192.168.50.10:{GUEST_HTTP_PORT}"
    );

    let mut child = Command::new("qemu-system-riscv64")
        .args(["-machine", "virt", "-nographic", "-bios", "default"])
        .args(["-global", "virtio-mmio.force-legacy=false"])
        .args([
            "-netdev",
            &netdev,
            "-device",
            "virtio-net-device,netdev=net0",
        ])
        .arg("-kernel")
        .arg(&kernel)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn qemu-system-riscv64 — is QEMU installed?");

    let uart = Arc::new(Mutex::new(Vec::<u8>::with_capacity(8192)));
    let mut stdout = child.stdout.take().expect("qemu stdout");
    let sink = Arc::clone(&uart);
    let reader = thread::spawn(move || {
        let mut chunk = [0u8; 256];
        while let Ok(n) = stdout.read(&mut chunk) {
            if n == 0 {
                break;
            }
            sink.lock()
                .expect("uart lock")
                .extend_from_slice(&chunk[..n]);
        }
    });

    let start = Instant::now();
    // Stops early if QEMU exits (e.g. another process took the port
    // before QEMU bound the forward), so that failure is reported at
    // once and with QEMU's own message rather than as a timeout.
    let mut wait_for = |marker: &str| loop {
        let text = String::from_utf8_lossy(&uart.lock().expect("uart lock")).into_owned();
        if text.contains(marker) {
            break true;
        }
        if start.elapsed() >= wallclock || matches!(child.try_wait(), Ok(Some(_))) {
            break false;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let opened = wait_for(ACCEPT_WINDOW_OPEN);

    let mut response = Vec::new();
    if opened {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, host_port));
        let remaining = wallclock
            .saturating_sub(start.elapsed())
            .max(Duration::from_secs(1));
        if let Ok(mut s) = TcpStream::connect_timeout(&addr, remaining) {
            let _ = s.set_read_timeout(Some(remaining));
            let _ = s.write_all(b"GET / HTTP/1.0\r\nHost: wari\r\n\r\n");
            let _ = s.read_to_end(&mut response);
        }
    }
    if !response.is_empty() {
        let _ = wait_for(HTTP_SERVED);
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    let mut text = String::from_utf8_lossy(&uart.lock().expect("uart lock")).into_owned();
    if !opened {
        if let Some(mut err) = child.stderr.take() {
            let mut msg = String::new();
            let _ = err.read_to_string(&mut msg);
            if !msg.is_empty() {
                text.push_str("\n[qemu stderr] ");
                text.push_str(&msg);
            }
        }
    }
    (text, String::from_utf8_lossy(&response).into_owned())
}

fn boot_capture(kernel: &Path, wallclock: Duration, extra_args: &[&str]) -> String {
    assert!(
        kernel.exists(),
        "kernel ELF not found at {:?}. Run `make build` first.",
        kernel,
    );

    let mut child = Command::new("qemu-system-riscv64")
        .args(["-machine", "virt", "-nographic", "-bios", "default"])
        .args(extra_args)
        .arg("-kernel")
        .arg(kernel)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn qemu-system-riscv64 — is QEMU installed?");

    let mut stdout = child.stdout.take().expect("qemu stdout");
    let start = Instant::now();

    let handle = thread::spawn(move || {
        let mut buf = Vec::with_capacity(8192);
        let mut chunk = [0u8; 256];
        while start.elapsed() < wallclock {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
        buf
    });

    thread::sleep(wallclock + Duration::from_millis(500));
    let _ = child.kill();
    let _ = child.wait();

    let captured = handle.join().expect("reader thread panicked");
    String::from_utf8_lossy(&captured).into_owned()
}

/// Markers the kernel emits during a Phase-0 boot. Tests assert their
/// presence/absence to verify the kernel survived an adversarial input.
pub mod markers {
    /// `kernel/src/main.rs::report_heap` (`sec-probes` kernels only):
    /// the kernel heap cursor before any probe ran.
    pub const HEAP_BEFORE_PROBES: &str = "before probes";

    /// As [`HEAP_BEFORE_PROBES`], after the scheduler ran out of
    /// tenants.
    pub const HEAP_AFTER_PROBES: &str = "after probes";

    /// The kernel heap cursor a `sec-probes` kernel printed at `when`
    /// ([`HEAP_BEFORE_PROBES`] or [`HEAP_AFTER_PROBES`]), or `None` if
    /// that line is missing or malformed.
    ///
    /// ```
    /// use wari_security_tests::markers::{heap_cursor, HEAP_AFTER_PROBES};
    /// let text = "[heap] after probes: cursor=0x41200000 end=0x42000000\r\n";
    /// assert_eq!(heap_cursor(text, HEAP_AFTER_PROBES), Some(0x4120_0000));
    /// assert_eq!(heap_cursor("[heap] after probes: cursor=zz", HEAP_AFTER_PROBES), None);
    /// ```
    pub fn heap_cursor(text: &str, when: &str) -> Option<u64> {
        let prefix = format!("[heap] {when}: cursor=0x");
        let rest = &text[text.find(&prefix)? + prefix.len()..];
        let digits = rest.split(|c: char| !c.is_ascii_hexdigit()).next()?;
        u64::from_str_radix(digits, 16).ok()
    }

    /// `kernel/src/umode.rs`: the well-behaved U-mode stub made its
    /// `ecall`, got the right answer back and exited 0 (ADR-004 step 1).
    pub const UMODE_STUB_OK: &str = "[umode] stub: echo ecall returned, exit 0";

    /// `kernel/src/umode.rs`: the hostile stub's read of a kernel
    /// address faulted in U-mode and only the stub was ended.
    pub const UMODE_HOSTILE_KILLED: &str = "[umode] hostile stub killed: load page fault";

    /// `kernel/src/umode.rs`: process A's read of a VA that holds
    /// process B's page faulted (B itself read it fine), and B's page
    /// kept its contents (ADR-004 step 2, INV-28).
    pub const UMODE_CROSS_SPACE_KILLED: &str = "[umode] cross-space read killed: load page fault";

    /// `kernel/src/umode.rs`: the IPC-buffer stub's own line, written
    /// from U-mode through `SYS_WRITE` (ADR-004 step 3a, INV-31).
    pub const UMODE_IPC_WRITE_OUTPUT: &str = "[umode] hello from U-mode, through the IPC buffer";

    /// `kernel/src/umode.rs`: `SYS_WRITE` returned the length written,
    /// and a length beyond the IPC buffer, a descriptor other than
    /// stdout and an unknown syscall number were answered with an
    /// error, not obeyed and not a kill.
    pub const UMODE_IPC_WRITE_REFUSALS: &str = "[umode] ipc-buffer write: SYS_WRITE returned its length; oversize length, other descriptor and unknown syscall refused";

    /// `kernel/src/umode.rs`: a process with no IPC buffer, and one
    /// with code at the IPC-buffer VA, got `NotMapped` from `SYS_WRITE`
    /// and were not killed (INV-31).
    pub const UMODE_IPC_MISSING_REFUSED: &str = "[umode] ipc-buffer missing: SYS_WRITE with no IPC buffer, or code at its address, returned NotMapped";

    /// `kernel/src/umode.rs`: `map_zeroed` refused a remap, a VA
    /// outside the user window and kernel flags (INV-28).
    pub const UMODE_SPACE_REFUSALS: &str =
        "[umode] address-space refusals: remap, out-of-window and kernel-flag mappings rejected";

    /// `kernel/src/umode.rs`: after destroying every test address
    /// space the page allocator has exactly as many free pages as
    /// before the self-test.
    pub const UMODE_SPACES_FREED: &str = "[umode] address spaces destroyed, every page returned";

    /// `kernel/src/umode.rs`: printed after every stub, from S-mode.
    pub const UMODE_KERNEL_CONTINUES: &str = "[umode] kernel continues";

    /// Any self-test outcome other than the expected one.
    pub const UMODE_FAILED: &str = "FAILED, got";

    /// Printed when the HTTP demo's first accept window opens: from
    /// here a client connection reaches a listening socket.
    pub const ACCEPT_WINDOW_OPEN: &str = "[accept] window open h=0";

    /// Printed by the HTTP demo tenant after its reply went out. A
    /// client can read the reply before the tenant gets to print it.
    pub const HTTP_SERVED: &str = "http: served 200 OK";

    /// Printed by the kernel after `runtime::run_tier2_uart` succeeds.
    /// If absent, signature verification or driver instantiation
    /// failed — the kernel halted in `kmain`'s wfi loop.
    pub const TIER2_LOADED: &str = "tier-2 uart driver loaded";

    /// Printed by `kmain` when the Tier-2 UART driver is refused
    /// (signature, manifest or instantiation), followed by the typed
    /// error; the kernel then idles in `wfi`.
    pub const TIER2_UART_REFUSED: &str = "tier-2 uart load failed";

    /// Printed by `apps/sockleak` once it holds every free socket,
    /// right before it ends its life (prefix shared by the instance
    /// that traps and the one that revokes its Net cap).
    pub const SOCKLEAK_HOLDING: &str = "[sockleak] holding every free socket";

    /// Printed by `apps/sockleak` when the driver had no socket left
    /// for it: an earlier dead tenant still owns them.
    pub const SOCKLEAK_NONE_LEFT: &str = "[sockleak] no socket available";

    /// Tail of the scheduler's line after it closes the sockets a
    /// terminated tenant left open (`kernel/src/sched/mod.rs`:
    /// `[sched] proc_id=<n> left <k> socket(s) open, closed`).
    pub const SOCKETS_CLOSED_AT_EXIT: &str = "socket(s) open, closed";

    /// `apps/sockleak`: after `cap_delete` of every Socket cap, all
    /// the sockets were available again.
    pub const SOCKLEAK_DELETE_OK: &str = "[sockleak] cap_delete: sockets came back";

    /// `apps/sockleak`: with a `cap_copy` of a Socket cap alive, the
    /// driver did not hand that socket out again.
    pub const SOCKLEAK_COPY_OK: &str = "[sockleak] cap_copy: the copy keeps its socket";

    /// `apps/sockleak`: `cap_delete` freed the caps but not the
    /// driver sockets.
    pub const SOCKLEAK_DELETE_LEAK: &str = "cap_delete: LEAK";

    /// `apps/sockleak`: a socket still named by a cap was handed out
    /// again — two caps, possibly of two tenants, on one socket.
    pub const SOCKLEAK_COPY_ALIAS: &str = "cap_copy: ALIAS";

    /// `apps/sockleak`: after `cap_revoke` of a Socket cap with a
    /// minted child, all the sockets were available again.
    pub const SOCKLEAK_REVOKE_OK: &str = "[sockleak] cap_revoke: sockets came back";

    /// `apps/sockleak`: `cap_revoke` freed the caps but not the
    /// driver socket.
    pub const SOCKLEAK_REVOKE_LEAK: &str = "cap_revoke: LEAK";

    /// `apps/sockleak` (ADR-006 step 2): the tenant's Net cap carries its
    /// proc id as badge, and a child minted asking for another badge
    /// kept the proc id.
    pub const SOCKLEAK_BADGE_OK: &str = "[sockleak] Net badge: my proc id, kept on a re-badge";

    /// `apps/sockleak`: the Net badge is not the tenant's proc id.
    pub const SOCKLEAK_BADGE_WRONG: &str = "Net badge: WRONG";

    /// `apps/sockleak`: a child of the badged Net cap took another badge.
    pub const SOCKLEAK_BADGE_REBADGED: &str = "Net badge: REBADGED";

    /// `apps/sockleak` (ADR-006): `cap_copy` then `cap_revoke` of the
    /// original took the copy too, so the socket came back.
    pub const SOCKLEAK_COPY_REVOKED_OK: &str = "[sockleak] cap_copy then revoke: the copy went too";

    /// `apps/sockleak` (ADR-006): the copy survived the revoke of its
    /// source — the revocation bypass `cap_copy`-as-child closes.
    pub const SOCKLEAK_COPY_SURVIVED: &str = "cap_copy then revoke: SURVIVED";

    /// `apps/sockleak` (ADR-006): the copy could not be made, so the
    /// case proved nothing.
    pub const SOCKLEAK_COPY_SETUP: &str = "cap_copy then revoke: SETUP FAILED";

    /// `apps/sockleak` (PM-88): after deleting the middle cap of a
    /// Socket → child → grandchild chain, a revoke of the Socket cap
    /// still took the grandchild, so the socket came back.
    pub const SOCKLEAK_ORPHAN_OK: &str =
        "[sockleak] cap_delete of a middle cap: revoke still reached it";

    /// `apps/sockleak` (PM-88): the grandchild survived the revoke and
    /// kept the socket allocated.
    pub const SOCKLEAK_ORPHAN_LEAK: &str = "cap_delete of a middle cap: ORPHAN";

    /// `apps/sockleak` (PM-88): the Socket → child → grandchild chain
    /// could not be built, so the case proved nothing.
    pub const SOCKLEAK_ORPHAN_SETUP: &str = "cap_delete of a middle cap: SETUP FAILED";

    /// `apps/hello` (PM-114): the executor received the planner's
    /// messages with the planner's proc id as badge, not the bogus
    /// value the planner wrote there.
    pub const IPC_SENDER_BADGE_SEALED: &str = "executor: sender badge = planner id";

    /// `apps/hello` (PM-114): the badge the executor received is the
    /// one the planner wrote, so a sender can pose as any tenant.
    pub const IPC_SENDER_BADGE_FORGED: &str = "executor: sender badge FORGED";

    /// `apps/hello` (PM-114): the planner received the executor's
    /// replies with the executor's proc id as badge.
    pub const IPC_REPLY_BADGE_SEALED: &str = "planner: reply badge = executor id";

    /// `apps/hello` (PM-114): the reply carried the badge the executor
    /// wrote.
    pub const IPC_REPLY_BADGE_FORGED: &str = "planner: reply badge FORGED";

    /// Tail of the kernel's line after a `cap_revoke` took the last
    /// cap of some sockets and the kernel closed them
    /// (`kernel/src/cap/syscall.rs`: `[cap] proc_id=<n> revoke left
    /// <k> socket(s) without a cap, closed`).
    pub const SOCKETS_CLOSED_AT_REVOKE: &str = "socket(s) without a cap, closed";

    /// Banner line of a kernel built with `--features dev-keys`: it
    /// trusts the in-tree dev key (`kernel/src/boot.rs`).
    pub const DEV_KEYS_BANNER: &str = "DEV SIGNING KEY ACCEPTED";

    /// Prefix of every per-instance line the Tier-1 runner prints
    /// (`kernel/src/runtime/tier1_pool.rs::settle`): `[t1:<proc_id>]`
    /// followed by one of the `T1_*` events below. The proc id is
    /// handed out at boot and shifts whenever the daemon set changes,
    /// so tests match on the event with [`tier1_event`] rather than
    /// on a literal line.
    pub const TIER1_PREFIX: &str = "[t1:";

    /// Tier-1 instance called `proc_exit(0)`.
    pub const T1_EXIT_0: &str = "exit(0)";

    /// wasmi trapped inside the instance (OOB load, unreachable, …);
    /// the kernel logged the trap kind and faulted only that tenant.
    pub const T1_TRAP: &str = "runtime trap";

    /// `_start` returned without `proc_exit`: protocol violation the
    /// kernel treats as `exit(0)`.
    pub const T1_RETURNED: &str = "returned cleanly without proc_exit";

    /// The instance burned its whole per-step fuel budget without
    /// yielding (`wari_sched::TIER1_FUEL_PER_STEP`) and was faulted.
    pub const T1_OUT_OF_FUEL: &str = "out of fuel";

    /// Does any line of `text` say the scheduler faulted a Tier-1
    /// instance (`kernel/src/sched/mod.rs`: `[sched] Tier-1 instance
    /// proc_id=<n> faulted`)? This is the typed-rejection terminal
    /// state: a load failure or a trap ends here, never in a panic.
    ///
    /// ```
    /// use wari_security_tests::markers::sched_tier1_faulted;
    /// assert!(sched_tier1_faulted("[sched] Tier-1 instance proc_id=7 faulted\n"));
    /// assert!(!sched_tier1_faulted("[sched] Tier-1 instance proc_id=7 exited (code=0)"));
    /// ```
    pub fn sched_tier1_faulted(text: &str) -> bool {
        text.lines().any(|line| {
            line.starts_with("[sched] Tier-1 instance proc_id=") && line.ends_with(" faulted")
        })
    }

    /// Does any line of `text` read `[t1:<digits>] <event>…`?
    ///
    /// Pure string scan, no regex dependency. `event` is matched as a
    /// prefix of what follows the proc id, so `T1_TRAP` matches
    /// `[t1:3] runtime trap: MemoryOutOfBounds` as well.
    ///
    /// ```
    /// use wari_security_tests::markers::{tier1_event, T1_EXIT_0};
    /// assert!(tier1_event("boot\n[t1:12] exit(0)\n", T1_EXIT_0));
    /// assert!(!tier1_event("[hello] exit(0)", T1_EXIT_0)); // old format
    /// assert!(!tier1_event("[t1:] exit(0)", T1_EXIT_0));   // no proc id
    /// ```
    pub fn tier1_event(text: &str, event: &str) -> bool {
        text.lines().any(|line| {
            let Some(rest) = line.strip_prefix(TIER1_PREFIX) else {
                return false;
            };
            let id_len = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            if id_len == 0 {
                return false;
            }
            rest[id_len..]
                .strip_prefix("] ")
                .is_some_and(|tail| tail.starts_with(event))
        })
    }

    /// Printed by the kernel boot banner. Always expected — its
    /// absence indicates the kernel did not even boot.
    pub const BOOT_BANNER: &str = "Wari v0 build";

    /// Printed by the kernel once the Tier-2 net driver's smoltcp
    /// interface is up (`runtime::run_tier2_net`). Absent if VirtIO
    /// init failed — including when the driver's INV-25 self-check
    /// refused to proceed (`dma_escape.rs`).
    pub const NET_UP: &str = "[net] smoltcp interface up";

    /// `apps/ipcflood` (PM-115): one instance finished every round of
    /// its IPC flood. Printed once by the client and once by the server.
    pub const IPCFLOOD_DONE: &str = "[ipcflood] done";

    /// `apps/ipcflood`: an IPC call failed before the flood finished.
    pub const IPCFLOOD_FAILED: &str = "[ipcflood] ipc error";

    /// `kernel/src/runtime/tier1_pool.rs` (PM-115): the periodic report
    /// of the kernel heap, every 10 000 IPC blocks. Followed by the
    /// block count, then `cursor=0x…`.
    pub const HEAP_REPORT: &str = "[heap] ipc blocks=";

    /// `kernel/src/main.rs` (PM-115): at boot, with one block left in
    /// the small-block pool the kernel refused to block a tenant, and
    /// with two it accepted.
    pub const HEAP_FULL_POOL_REFUSES: &str =
        "[heap] self-test: a full small-block pool refuses a suspension";

    /// `kernel/src/runtime/heap.rs`: a small request found the pool
    /// full. Never expected in a test run.
    pub const HEAP_POOL_FULL: &str = "[heap] small-block pool full";
}
