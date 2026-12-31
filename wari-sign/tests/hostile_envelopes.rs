// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial: every altered Tier-2 envelope is rejected with the typed
//! error, never accepted, never a panic (INV-13, PM-128).
//!
//! ## What this verifies
//!
//! `verify_with` is the gate between attacker-controlled bytes and the
//! wasm validator. Starting from one valid envelope this file attacks
//! it every way the format allows: each truncation length, each single
//! bit of the whole envelope, trailing bytes, a signature that belongs to
//! another payload or another signer, malleable and degenerate
//! encodings, and a seeded mutation loop. Two properties hold across all
//! of it:
//!
//! 1. only the exact original envelope is accepted;
//! 2. every rejection is `KernelError::BadWasm`.
//!
//! ## Keys
//!
//! Every key here is built from a fixed seed in this file. No secret in
//! `scripts/` or `~/.config/wari/` is read: the production key stays
//! with the architect (R8, INV-13), and the dev key is not needed
//! because the trust root is a parameter of `verify_with`.
//!
//! ## Prior art
//!
//! The degenerate-key and non-canonical-S cases are the ones in Chalkias
//! et al., "Taming the many EdDSAs" (2020). The seeded mutation loop is
//! a deterministic stand-in for a coverage-guided fuzzer: it runs on
//! every `cargo test`, where a `cargo-fuzz` target (nightly, see
//! `tests/fuzz/README.md`) does not.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use wari_error::KernelError;
use wari_sign::{verify_with, HEADER_LEN, PUBKEY_LEN, SIGNATURE_LEN};

const SEED_TRUSTED: [u8; 32] = [0xA5; 32];
const SEED_FOREIGN: [u8; 32] = [0x5A; 32];

/// Little-endian encoding of the ed25519 group order
/// L = 2^252 + 27742317777372353535851937790883648493.
const GROUP_ORDER: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

/// Compressed Edwards encoding of the identity point (order 1).
const IDENTITY: [u8; 32] = {
    let mut b = [0u8; 32];
    b[0] = 1;
    b
};

fn key(seed: &[u8; 32]) -> SigningKey {
    SigningKey::from_bytes(seed)
}

fn payload() -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    wasm.extend((0u8..56).map(|i| i.wrapping_mul(37).wrapping_add(11)));
    wasm
}

/// `pubkey_field || signature || wasm`, signed by `signer`.
fn envelope(pubkey_field: &[u8; 32], signer: &SigningKey, wasm: &[u8]) -> Vec<u8> {
    let mut e = Vec::new();
    e.extend_from_slice(pubkey_field);
    e.extend_from_slice(&signer.sign(wasm).to_bytes());
    e.extend_from_slice(wasm);
    e
}

fn trusted() -> [u8; PUBKEY_LEN] {
    key(&SEED_TRUSTED).verifying_key().to_bytes()
}

fn valid() -> Vec<u8> {
    envelope(&trusted(), &key(&SEED_TRUSTED), &payload())
}

fn assert_rejected(trusted: &[u8; 32], bytes: &[u8], what: &str) {
    assert_eq!(
        verify_with(trusted, bytes),
        Err(KernelError::BadWasm),
        "{what}: accepted or wrong error",
    );
}

#[test]
fn control_valid_envelope_is_accepted_and_returns_the_payload() {
    let e = valid();
    assert_eq!(verify_with(&trusted(), &e), Ok(&payload()[..]));
}

#[test]
fn every_truncation_is_rejected() {
    let e = valid();
    for len in 0..e.len() {
        assert_rejected(&trusted(), &e[..len], &format!("truncated to {len} bytes"));
    }
}

#[test]
fn every_single_bit_of_the_envelope_is_load_bearing() {
    let e = valid();
    for byte in 0..e.len() {
        for bit in 0..8 {
            let mut m = e.clone();
            m[byte] ^= 1 << bit;
            assert_rejected(&trusted(), &m, &format!("bit {bit} of byte {byte} flipped"));
        }
    }
}

#[test]
fn trailing_bytes_change_the_signed_message() {
    let e = valid();
    for extra in [1usize, 2, 31, 96, 4096] {
        let mut m = e.clone();
        m.extend(std::iter::repeat_n(0u8, extra));
        assert_rejected(&trusted(), &m, &format!("{extra} trailing bytes"));
    }
}

#[test]
fn a_signature_does_not_travel_to_another_payload() {
    let e = valid();
    let mut other = payload();
    other.push(0);
    let mut m = e[..HEADER_LEN].to_vec();
    m.extend_from_slice(&other);
    assert_rejected(&trusted(), &m, "header of one module on another payload");
}

#[test]
fn a_self_consistent_envelope_from_another_signer_is_rejected() {
    // The attacker signs honestly with their own key and names it in the
    // header: every internal check passes except "is it the trusted key".
    let foreign = key(&SEED_FOREIGN);
    let e = envelope(&foreign.verifying_key().to_bytes(), &foreign, &payload());
    assert_rejected(&trusted(), &e, "valid signature by an untrusted key");
}

#[test]
fn the_trusted_key_in_the_header_does_not_vouch_for_a_foreign_signature() {
    let e = envelope(&trusted(), &key(&SEED_FOREIGN), &payload());
    assert_rejected(&trusted(), &e, "trusted key field, foreign signature");
}

#[test]
fn degenerate_headers_are_rejected() {
    // The 0x00 / 0xFF headers are refused at the key comparison; only the
    // zero-signature case below reaches `verify_strict`.
    let wasm = payload();
    for fill in [0x00u8, 0xFF] {
        let mut e = vec![fill; HEADER_LEN];
        e.extend_from_slice(&wasm);
        assert_rejected(&trusted(), &e, &format!("header filled with {fill:#04x}"));
    }
    let mut zero_sig = valid();
    zero_sig[PUBKEY_LEN..HEADER_LEN].fill(0);
    assert_rejected(&trusted(), &zero_sig, "all-zero signature");
}

#[test]
fn a_non_canonical_s_is_rejected() {
    // S' = S + L encodes the same scalar a second way. A verifier that
    // accepts both makes a signature malleable; `verify_strict` does not.
    let mut e = valid();
    let s = &mut e[PUBKEY_LEN + 32..HEADER_LEN];
    let mut carry = 0u16;
    for (b, l) in s.iter_mut().zip(GROUP_ORDER) {
        let sum = u16::from(*b) + u16::from(l) + carry;
        *b = sum as u8;
        carry = sum >> 8;
    }
    assert_eq!(carry, 0, "S + L must still fit 32 bytes (S < L)");
    assert_rejected(&trusted(), &e, "non-canonical S");
}

#[test]
fn a_small_order_trusted_key_cannot_be_forged_against() {
    // The identity point as the "key" and (R = identity, S = 0) as the
    // "signature" verifies for EVERY message under plain `verify`. The
    // first assert proves the test is not vacuous; the second is the
    // gate refusing it.
    let mut sig = [0u8; SIGNATURE_LEN];
    sig[..32].copy_from_slice(&IDENTITY);
    let wasm = payload();
    let weak = VerifyingKey::from_bytes(&IDENTITY).expect("identity decodes");
    assert!(
        weak.verify_strict(&wasm, &Signature::from_bytes(&sig))
            .is_err(),
        "verify_strict must refuse a small-order key",
    );
    assert!(
        ed25519_dalek::Verifier::verify(&weak, &wasm, &Signature::from_bytes(&sig)).is_ok(),
        "plain verify accepts the forgery, so the strict path is what protects us",
    );

    let mut e = IDENTITY.to_vec();
    e.extend_from_slice(&sig);
    e.extend_from_slice(&wasm);
    assert_rejected(&IDENTITY, &e, "forged against a small-order trusted key");
}

#[test]
fn an_undecodable_trusted_key_rejects_everything() {
    let mut undecodable = 0;
    for first in 0u8..=255 {
        let mut k = [0u8; 32];
        k[0] = first;
        k[31] = 0x7f;
        if VerifyingKey::from_bytes(&k).is_ok() {
            continue;
        }
        undecodable += 1;
        let mut e = k.to_vec();
        e.extend_from_slice(&[0u8; SIGNATURE_LEN]);
        e.extend_from_slice(&payload());
        assert_rejected(&k, &e, &format!("undecodable key starting {first:#04x}"));
    }
    assert!(undecodable > 0, "found no undecodable key: test is vacuous");
}

/// xorshift64* (Vigna, 2016): a fixed seed makes every run identical.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[test]
fn seeded_mutation_loop_accepts_only_the_original() {
    let original = valid();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);

    for round in 0..4_000u32 {
        let mut m = original.clone();
        match rng.below(4) {
            // Overwrite 1..=8 random bytes.
            0 => {
                for _ in 0..=rng.below(8) {
                    let i = rng.below(m.len());
                    m[i] = rng.next() as u8;
                }
            }
            // Cut at a random point.
            1 => m.truncate(rng.below(m.len() + 1)),
            // Grow with random bytes.
            2 => {
                for _ in 0..=rng.below(64) {
                    m.push(rng.next() as u8);
                }
            }
            // Pure noise of random length, with the trusted key in front
            // half the time so the signature check is actually reached.
            _ => {
                let mut noise: Vec<u8> = (0..rng.below(300)).map(|_| rng.next() as u8).collect();
                if rng.below(2) == 0 {
                    noise.splice(0..0, trusted());
                }
                m = noise;
            }
        }
        match verify_with(&trusted(), &m) {
            Ok(_) => assert_eq!(m, original, "round {round}: accepted an altered envelope"),
            Err(e) => assert_eq!(e, KernelError::BadWasm, "round {round}: wrong error"),
        }
    }
}
