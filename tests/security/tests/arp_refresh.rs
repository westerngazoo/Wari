// SPDX-License-Identifier: AGPL-3.0-only
//! A neighbor that talks to the guest is re-confirmed by a unicast ARP
//! request, and the neighbor answers it (PM-77).
//!
//! ## What this test verifies
//!
//! smoltcp 0.11 forgets a neighbor 60 s after learning it and drops the
//! packet that finds the entry expired; on the VF2 that was one lost
//! ping out of 80. The driver now re-confirms every neighbor that sends
//! it IPv4 traffic: at once, then every 30 s, so the entry is always
//! refilled before it expires. The schedule itself is host-tested in
//! `wari_net_wire::neighbor`; this test checks the glue end to end on
//! the wire:
//!
//! - QEMU's user-mode stack (host `192.168.50.2`) opens a TCP connection
//!   to the guest, so the guest receives IPv4 frames from it.
//! - The guest then sends an ARP request **unicast** to that host's MAC
//!   asking for `192.168.50.2` (not a broadcast: the probe goes only to
//!   the host that can answer).
//! - The host answers it with an ARP reply to the guest, which is what
//!   refills smoltcp's cache.
//!
//! The 30 s cadence and the expiry itself are not waited for here (a
//! 60 s QEMU run per test); they are covered by the host tests and by
//! the VF2 run with `ping -c 200`.

use std::time::Duration;

use wari_security_tests::{boot_kernel_capture_wire, markers, pcap_frames};

/// The guest's MAC: QEMU's default for the first NIC.
const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
/// The guest's address (`netcfg::IP`).
const GUEST_IP: [u8; 4] = [192, 168, 50, 10];
/// QEMU user-mode stack's host address (`host=` in the harness).
const HOST_IP: [u8; 4] = [192, 168, 50, 2];

/// As `dma_kernel_rings.rs`: the stack is up well inside the first
/// second, the poke goes out after it, the probe follows at once.
const WALLCLOCK: Duration = Duration::from_secs(8);
const POKE_AFTER: Duration = Duration::from_secs(4);

/// The source MAC of the first IPv4 frame from `ip`, if any.
fn mac_of_ipv4_sender(frames: &[&[u8]], ip: [u8; 4]) -> Option<[u8; 6]> {
    frames.iter().find_map(|f| {
        let ipv4 = f.get(12..14) == Some(&[0x08, 0x00][..]);
        (ipv4 && f.get(26..30) == Some(&ip[..]))
            .then(|| f.get(6..12).and_then(|m| m.try_into().ok()))
            .flatten()
    })
}

/// Is `f` an ARP frame with `op`, Ethernet `dst`/`src`, sender IP `spa`
/// and target IP `tpa`?
fn is_arp(f: &[u8], op: u8, dst: [u8; 6], src: [u8; 6], spa: [u8; 4], tpa: [u8; 4]) -> bool {
    f.get(12..14) == Some(&[0x08, 0x06][..])
        && f.get(20..22) == Some(&[0x00, op][..])
        && f.get(0..6) == Some(&dst[..])
        && f.get(6..12) == Some(&src[..])
        && f.get(28..32) == Some(&spa[..])
        && f.get(38..42) == Some(&tpa[..])
}

#[test]
fn a_talking_neighbor_is_reconfirmed_by_unicast_arp_and_answers() {
    let (text, wire) = boot_kernel_capture_wire(WALLCLOCK, POKE_AFTER);
    assert!(
        text.contains(markers::NET_UP),
        "net stack did not come up:\n{text}"
    );
    let frames = pcap_frames(&wire);

    // Control: the host really sent the guest IPv4 (the TCP SYN).
    let host_mac = mac_of_ipv4_sender(&frames, HOST_IP).unwrap_or_else(|| {
        panic!(
            "no IPv4 frame from {HOST_IP:?} on the wire ({} frames) — harness problem:\n{text}",
            frames.len()
        )
    });

    let probe = frames
        .iter()
        .position(|f| is_arp(f, 1, host_mac, GUEST_MAC, GUEST_IP, HOST_IP));
    let Some(probe) = probe else {
        panic!(
            "the guest never re-confirmed {HOST_IP:?} with a unicast ARP request to \
             {host_mac:02x?} ({} frames captured):\n{text}",
            frames.len()
        );
    };

    assert!(
        frames[probe..]
            .iter()
            .any(|f| is_arp(f, 2, GUEST_MAC, host_mac, HOST_IP, GUEST_IP)),
        "the neighbor never answered the probe, so the cache would not be refilled:\n{text}"
    );
    assert!(!text.contains("panicked at"), "rust panic:\n{text}");
}
