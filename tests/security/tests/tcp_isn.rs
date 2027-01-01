// SPDX-License-Identifier: AGPL-3.0-only
//! Adversarial: what an off-path attacker knows about the sequence
//! number of the next TCP connection.
//!
//! ## What this test verifies
//!
//! The kernel is booted twice and the host connects to the HTTP demo
//! each time. The test reads the guest's initial sequence number (ISN)
//! from the SYN-ACK on the virtual wire.
//!
//! **Today the two are identical, and this test pins that defect.**
//! `drivers/net` builds its smoltcp `Config` without setting
//! `random_seed`, so the generator behind every ISN starts at 0 on
//! every boot and the whole sequence can be computed by anyone who has
//! the source. RFC 6528 asks for an ISN an off-path attacker cannot
//! predict (the class of CVE-2020-27213 in embedded stacks): without
//! it, segments can be injected into a connection blind.
//!
//! The fix needs an entropy source, which is the architect's decision
//! (PM-136). Once the driver is seeded this assertion flips to
//! `assert_ne!`, which shows the value changes between boots and
//! nothing more: a weak, clock-based seed would pass it too.

use std::time::Duration;

use wari_security_tests::{boot_kernel_capture_wire, markers, pcap_frames};

/// Budget for one boot plus one connection.
const WALLCLOCK: Duration = Duration::from_secs(10);

/// When the host connects: the accept window opens well before this
/// under QEMU.
const CONNECT_AFTER: Duration = Duration::from_secs(4);

/// The guest's address and the demo's port.
const GUEST_IP: [u8; 4] = [192, 168, 50, 10];
const GUEST_PORT: u16 = 7000;

const ETHERTYPE_IPV4: [u8; 2] = [0x08, 0x00];
const IPPROTO_TCP: u8 = 6;
const TCP_SYN_ACK: u8 = 0x12;

/// The sequence number of `frame`, if it is a SYN-ACK sent by the
/// guest from the demo's port. `None` for any other or truncated frame.
fn guest_isn(frame: &[u8]) -> Option<u32> {
    if frame.get(12..14)? != ETHERTYPE_IPV4 || *frame.get(23)? != IPPROTO_TCP {
        return None;
    }
    if frame.get(26..30)? != GUEST_IP {
        return None;
    }
    let tcp = 14 + usize::from(frame.get(14)? & 0x0f) * 4;
    let header = frame.get(tcp..tcp + 14)?;
    let src_port = u16::from_be_bytes([header[0], header[1]]);
    if src_port != GUEST_PORT || header[13] & TCP_SYN_ACK != TCP_SYN_ACK {
        return None;
    }
    Some(u32::from_be_bytes([
        header[4], header[5], header[6], header[7],
    ]))
}

/// Boot once, connect once, return the ISN the guest chose.
fn isn_of_one_boot() -> u32 {
    let (text, wire) = boot_kernel_capture_wire(WALLCLOCK, CONNECT_AFTER);
    assert!(
        text.contains(markers::BOOT_BANNER),
        "kernel did not boot:\n{text}",
    );
    pcap_frames(&wire)
        .into_iter()
        .find_map(guest_isn)
        .unwrap_or_else(|| panic!("no SYN-ACK from the guest on the wire:\n{text}"))
}

#[test]
fn the_isn_repeats_across_boots_which_is_a_known_defect() {
    let first = isn_of_one_boot();
    let second = isn_of_one_boot();
    println!("guest ISN: boot 1 = {first:#010x}, boot 2 = {second:#010x}");
    assert_eq!(
        first, second,
        "the ISN now differs between boots: if the net driver is seeded, \
         flip this to assert_ne! and close the defect",
    );
}
