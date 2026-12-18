// SPDX-License-Identifier: AGPL-3.0-only
//! Embedded raw Tier-1 security probe (feature `sec-probes`).
//!
//! The probe is whatever wasm file the build names in
//! `WARI_SEC_PROBE_WASM` (an absolute path): an adversarial test
//! writes its module there and builds this kernel around it
//! (`tests/security/src/lib.rs::boot_probe_kernel`). The kernel knows
//! nothing about any particular probe, so the security harness grows
//! without the shipped kernel carrying attack code or spending a proc
//! id on it.
//!
//! Like the hello blob it replaces, the probe rides the image
//! unsigned and inherits the image's provenance — which is why this
//! file only exists in a QEMU-only build (`main.rs` refuses the
//! feature on any other platform).

/// Raw `.wasm` bytes of the probe. No envelope.
pub static PROBE_WASM: &[u8] = include_bytes!(env!("WARI_SEC_PROBE_WASM"));
