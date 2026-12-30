// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial: a Tier-2 driver with ONE flipped signature bit is refused.
//!
//! ## What this test verifies
//!
//! `signing_key_custody` shows a production-keyed kernel refuses a
//! dev-signed driver: the wrong signer. This is the other half of
//! INV-13: the right signer, a well-formed `.wasm`, and a signature
//! damaged by a single bit. The wasm is untouched, so the only thing that
//! can refuse it is the signature check; if `sign::verify` ever stopped
//! looking at the signature, this driver would instantiate.
//!
//! Expected: the kernel (which trusts the dev key, and says so) prints
//! `tier-2 uart load failed: BadWasm`, never `tier-2 uart driver
//! loaded`, and nothing panics. The exhaustive per-bit and per-length
//! coverage of the verifier itself is on the host, in
//! `wari-sign/tests/hostile_envelopes.rs`; this test covers the wiring
//! between the loader and that verifier on the real kernel.
//!
//! ## How it tampers
//!
//! The kernel `include_bytes!`s `build/drivers/uart-qemu.signed.wasm`,
//! so the test swaps the flipped copy into place, builds a kernel into
//! its own target directory (`target/tamper-sig/`, like
//! `signing_key_custody` does with `target/prod-key/`), and restores the
//! original bytes before booting, also when it panics. The control is
//! `signing_key_custody::dev_kernel_accepts_dev_signed_drivers_and_says_so`:
//! the same kernel configuration with the untouched driver loads.

use std::path::PathBuf;
use std::process::Command;

use wari_security_tests::{boot_kernel_capture_at, markers, workspace_root, DEFAULT_WALLCLOCK};

/// Offset of the first signature byte in the envelope (after the
/// 32-byte public key; `kernel/src/runtime/sign.rs`).
const SIGNATURE_OFFSET: usize = 32;

/// Puts the original driver envelope back when dropped.
struct RestoreDriver {
    path: PathBuf,
    original: Vec<u8>,
}

impl Drop for RestoreDriver {
    fn drop(&mut self) {
        // Best effort by design: a failed restore is reported by the
        // next `make build`, which regenerates the file.
        let _ = std::fs::write(&self.path, &self.original);
    }
}

#[test]
fn driver_with_one_flipped_signature_bit_is_refused() {
    let root = workspace_root();
    let driver = root.join("build/drivers/uart-qemu.signed.wasm");
    let original =
        std::fs::read(&driver).expect("staged UART driver missing: run `make build` first");

    // Precondition: signed by the dev key, so the dev-keyed kernel below
    // would accept it untouched. Otherwise the refusal proves nothing.
    let dev_pubkey = std::fs::read(root.join("scripts/dev-keys/wari-dev.ed25519.pub"))
        .expect("dev public key missing");
    assert!(
        original.starts_with(&dev_pubkey),
        "staged driver is not dev-signed: run `make build` first",
    );

    let mut tampered = original.clone();
    tampered[SIGNATURE_OFFSET] ^= 0x01;
    assert_ne!(tampered, original);

    let target_dir = root.join("target/tamper-sig");
    let restore = RestoreDriver {
        path: driver.clone(),
        original,
    };
    std::fs::write(&driver, &tampered).expect("could not stage the tampered driver");
    let built = Command::new("cargo")
        .current_dir(root.join("kernel"))
        .args(["build", "--release", "--no-default-features"])
        .args(["--features", "qemu,dev-keys"])
        .arg("--target-dir")
        .arg(&target_dir)
        .status()
        .expect("failed to spawn cargo");
    drop(restore);
    assert!(
        built.success(),
        "kernel with the tampered driver did not build"
    );

    let kernel = target_dir.join("riscv64gc-unknown-none-elf/release/wari");
    let text = boot_kernel_capture_at(&kernel, DEFAULT_WALLCLOCK);

    assert!(
        text.contains(markers::BOOT_BANNER),
        "kernel did not boot:\n{text}",
    );
    assert!(
        text.contains(markers::DEV_KEYS_BANNER),
        "kernel does not trust the dev key, so the refusal below proves nothing:\n{text}",
    );
    assert!(
        text.contains(&format!("{}: BadWasm", markers::TIER2_UART_REFUSED)),
        "tampered driver was not refused with the typed error:\n{text}",
    );
    assert!(
        !text.contains(markers::TIER2_LOADED),
        "a driver with a damaged signature loaded:\n{text}",
    );
    assert!(!text.contains("panicked at"), "rust panic:\n{text}");
}
