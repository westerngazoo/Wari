// SPDX-License-Identifier: AGPL-3.0-only
//! Tier-2 signed-envelope verifier (INV-13), as pure logic.
//!
//! Extracted from `kernel/src/runtime/sign.rs` (host-testing program,
//! `docs/kernel-host-testing-design.md`) so the gate that decides which
//! bytes become code can be attacked from the host: every bit, every
//! truncation, every key. The kernel keeps the trust root
//! (`ACCEPTED_PUBKEY`) and calls [`verify_with`] through a shim.
//!
//! ## Envelope layout (96-byte fixed header)
//!
//! ```text
//! offset  length  field
//! 0       32      ed25519 public key (must equal the trusted key)
//! 32      64      ed25519 signature over the trailing wasm_bytes
//! 96      ..      raw .wasm bytes (returned to the caller on success)
//! ```
//!
//! There is no length field: the payload is "everything after the
//! header", so a truncated or extended envelope changes the signed
//! message and fails the signature, it cannot be mis-framed.
//!
//! The layout and the choice of `ed25519-dalek` are justified in the
//! kernel shim's docstring (`kernel/src/runtime/sign.rs`, Why/How
//! depth); they did not change in the extraction.
//!
//! # Example
//!
//! ```
//! use ed25519_dalek::{Signer, SigningKey};
//! use wari_sign::{verify_with, HEADER_LEN};
//!
//! let key = SigningKey::from_bytes(&[7u8; 32]);
//! let trusted = key.verifying_key().to_bytes();
//! let wasm = b"\0asm\x01\0\0\0";
//!
//! let mut envelope = Vec::new();
//! envelope.extend_from_slice(&trusted);
//! envelope.extend_from_slice(&key.sign(wasm).to_bytes());
//! envelope.extend_from_slice(wasm);
//! assert_eq!(verify_with(&trusted, &envelope), Ok(&wasm[..]));
//!
//! // One flipped bit anywhere is rejected with the typed error.
//! envelope[HEADER_LEN] ^= 1;
//! assert!(verify_with(&trusted, &envelope).is_err());
//! ```

#![cfg_attr(not(test), no_std)]

use ed25519_dalek::{Signature, VerifyingKey};
use wari_error::KernelError;

/// Length of the public-key field in the envelope.
pub const PUBKEY_LEN: usize = 32;

/// Length of the signature field in the envelope.
pub const SIGNATURE_LEN: usize = 64;

/// Total fixed header length.
pub const HEADER_LEN: usize = PUBKEY_LEN + SIGNATURE_LEN;

/// Verify a signed Tier-2 envelope against one trusted public key.
///
/// On success returns the subslice of `envelope` after the 96-byte
/// header, the raw `.wasm` bytes the caller hands to the validator.
/// Callers that need the payload's offset compute it from the returned
/// slice (`payload.as_ptr() - envelope.as_ptr()`), so the layout math
/// has one owner: this crate.
///
/// # Preconditions
///
/// None. `envelope` may be empty, truncated, oversized or random: this
/// function is a trust boundary and takes attacker bytes.
///
/// # Postconditions
///
/// `Ok(p)` implies: `envelope.len() >= HEADER_LEN`, the envelope's key
/// field equals `trusted`, and `p` is exactly `envelope[HEADER_LEN..]`,
/// whose ed25519 signature (canonical, by a key that is not small-order)
/// is the one in the header.
///
/// # Errors
///
/// `KernelError::BadWasm` for every failure: short envelope, key field
/// different from `trusted`, key or signature that does not decode,
/// signature that does not verify, signature not in canonical form,
/// `trusted` of small order. The errors collapse on purpose: the caller
/// does not need to tell them apart, and one answer leaks nothing about
/// which check failed.
///
/// # Panics
///
/// Never. No `unwrap`, no arithmetic, no indexing: `split_at` is reached
/// only after the length guard, and every conversion is fallible and
/// returns the typed error (R5).
///
/// # Prior art
///
/// `verify_strict` rather than `verify`: it also rejects small-order
/// keys and non-canonical signatures, so one message has one accepted
/// signature (Chalkias et al., "Taming the many EdDSAs", 2020).
pub fn verify_with<'a>(
    trusted: &[u8; PUBKEY_LEN],
    envelope: &'a [u8],
) -> Result<&'a [u8], KernelError> {
    if envelope.len() < HEADER_LEN {
        return Err(KernelError::BadWasm);
    }

    let (header, wasm_bytes) = envelope.split_at(HEADER_LEN);
    let (pubkey_bytes, sig_bytes) = header.split_at(PUBKEY_LEN);

    // The envelope names its signer; only the trusted signer counts.
    if pubkey_bytes != trusted {
        return Err(KernelError::BadWasm);
    }

    let sig_array: [u8; SIGNATURE_LEN] = sig_bytes.try_into().map_err(|_| KernelError::BadWasm)?;
    let verifying_key = VerifyingKey::from_bytes(trusted).map_err(|_| KernelError::BadWasm)?;
    let signature = Signature::from_bytes(&sig_array);

    verifying_key
        .verify_strict(wasm_bytes, &signature)
        .map_err(|_| KernelError::BadWasm)?;

    Ok(wasm_bytes)
}
