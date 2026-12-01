// SPDX-License-Identifier: AGPL-3.0-only
//! Which neighbor to re-confirm by ARP, and when: the pure schedule
//! that keeps smoltcp's neighbor cache from expiring under live traffic.
//!
//! # The defect this exists for
//!
//! smoltcp 0.11 forgets a neighbor 60 s after it learned it
//! (`neighbor.rs`, `ENTRY_LIFETIME`) and fills the cache only from ARP
//! packets. When the entry expires, the next packet to that neighbor
//! triggers an ARP request and is **dropped**, not queued
//! (`NeighborPending`). TCP retransmits and never notices; an ICMP echo
//! reply is lost. On the VF2 that was the one lost ping out of 80,
//! always the same sequence number, since build 170.
//!
//! # The fix, and its prior art
//!
//! Re-confirm a neighbor that is still talking to us *before* the
//! cache forgets it: every [`REFRESH_INTERVAL_MS`] send it a unicast
//! ARP request ([`crate::arp_request`]); its reply refills the cache.
//!
//! - lwIP (the stack usually paired with seL4) does this: an entry
//!   that is in use and about to expire is re-requested first
//!   (`etharp.c`, `ETHARP_STATE_STABLE_REREQUESTING`, unicast with
//!   `ARP_AGE_REREQUEST_USED_UNICAST`).
//! - Linux reaches the same result differently: an old entry goes
//!   `STALE` and keeps being used while NUD probes confirm it, and up
//!   to `unres_qlen` packets are queued while an address resolves.
//!
//! Doing it in the driver keeps smoltcp unpatched: smoltcp 0.11 has no
//! public API to fill its cache, but it does fill it from the reply to
//! a request we send.
//!
//! # Trust
//!
//! Every input is a frame from the network, so every input is hostile
//! until filtered: only unicast IPv4 senders in our own subnet, other
//! than ourselves and the subnet's broadcast address, are recorded, and
//! the table never holds more than `N` neighbors. A flood of spoofed
//! senders evicts entries; it cannot grow memory or the probe rate
//! (at most `N` probes per interval).

use crate::{IPV4_LEN, MAC_LEN};

/// How often a live neighbor is re-confirmed, in milliseconds.
///
/// Half of smoltcp 0.11's 60 s `ENTRY_LIFETIME`, so the reply to one
/// probe refills the entry with a full interval of margin before it
/// would expire, even if one probe or its reply is lost.
pub const REFRESH_INTERVAL_MS: u64 = 30_000;

/// A neighbor silent for this long is no longer re-confirmed, in
/// milliseconds: equal to smoltcp's lifetime, past which its entry
/// would have been forgotten anyway. Probing a host that stopped
/// talking to us would be noise on the network.
pub const ACTIVE_WINDOW_MS: u64 = 60_000;

/// Bytes of Ethernet header before the IPv4 header.
const ETH_HEADER_LEN: usize = 14;
/// Offset of the EtherType within the Ethernet header.
const OFF_ETHERTYPE: usize = 12;
/// Offset of the source MAC within the Ethernet header.
const OFF_SRC_MAC: usize = 6;
/// Minimum IPv4 header length (IHL = 5).
const IPV4_MIN_HEADER_LEN: usize = 20;
/// Offset of the source address within the IPv4 header.
const OFF_IPV4_SRC: usize = 12;
/// EtherType of IPv4.
const ETHERTYPE_IPV4: [u8; 2] = [0x08, 0x00];
/// IPv4 version nibble.
const IPV4_VERSION: u8 = 4;
/// Group bit of the first MAC octet (IEEE 802: 1 = multicast/broadcast).
const MAC_GROUP_BIT: u8 = 0x01;

/// The sender of an IPv4-over-Ethernet frame: `(source MAC, source IP)`.
///
/// # Postconditions
///
/// `Some` only for a frame long enough to hold an Ethernet header and a
/// minimal IPv4 header, with EtherType IPv4 and IP version 4. No other
/// field is trusted or checked here; [`NeighborRefresh::heard`] filters
/// the addresses.
///
/// # Errors
///
/// `None` for anything else (short, ARP, IPv6, malformed).
///
/// # Example
///
/// ```
/// use wari_net_wire::neighbor::ipv4_sender;
/// let mut f = [0u8; 34];
/// f[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 7]);
/// f[12..14].copy_from_slice(&[0x08, 0x00]);
/// f[14] = 0x45;
/// f[26..30].copy_from_slice(&[10, 0, 0, 7]);
/// assert_eq!(ipv4_sender(&f), Some(([2, 0, 0, 0, 0, 7], [10, 0, 0, 7])));
/// assert_eq!(ipv4_sender(&f[..33]), None);
/// ```
pub fn ipv4_sender(frame: &[u8]) -> Option<([u8; MAC_LEN], [u8; IPV4_LEN])> {
    if frame.len() < ETH_HEADER_LEN + IPV4_MIN_HEADER_LEN
        || frame[OFF_ETHERTYPE..OFF_ETHERTYPE + 2] != ETHERTYPE_IPV4
        || frame[ETH_HEADER_LEN] >> 4 != IPV4_VERSION
    {
        return None;
    }
    let mut mac = [0u8; MAC_LEN];
    mac.copy_from_slice(&frame[OFF_SRC_MAC..OFF_SRC_MAC + MAC_LEN]);
    let src = ETH_HEADER_LEN + OFF_IPV4_SRC;
    let mut ip = [0u8; IPV4_LEN];
    ip.copy_from_slice(&frame[src..src + IPV4_LEN]);
    Some((mac, ip))
}

/// One neighbor being kept alive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    ip: [u8; IPV4_LEN],
    mac: [u8; MAC_LEN],
    /// Last time a frame from it arrived.
    last_heard_ms: u64,
    /// Last time it was probed; `None` until the first probe.
    last_probe_ms: Option<u64>,
}

/// A neighbor due for re-confirmation: where to send the ARP request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    /// The neighbor's MAC (the unicast destination of the request).
    pub mac: [u8; MAC_LEN],
    /// The neighbor's IPv4 address (the request's target).
    pub ip: [u8; IPV4_LEN],
}

/// The schedule: up to `N` live neighbors and when each was last probed.
///
/// Invariants: at most one entry per IP; every entry passed the
/// [`heard`](Self::heard) filter.
#[derive(Debug)]
pub struct NeighborRefresh<const N: usize> {
    our_ip: [u8; IPV4_LEN],
    netmask: u32,
    entries: [Option<Entry>; N],
}

impl<const N: usize> NeighborRefresh<N> {
    /// An empty schedule for an interface at `our_ip`/`prefix_len`.
    ///
    /// Preconditions: `prefix_len <= 32`; a larger value is treated as
    /// 32 (a single-host network, where no neighbor is ever recorded).
    pub const fn new(our_ip: [u8; IPV4_LEN], prefix_len: u8) -> Self {
        let netmask = if prefix_len == 0 {
            0
        } else if prefix_len >= 32 {
            u32::MAX
        } else {
            u32::MAX << (32 - prefix_len)
        };
        Self {
            our_ip,
            netmask,
            entries: [None; N],
        }
    }

    /// Record that a frame from `mac`/`ip` arrived at `now_ms`.
    ///
    /// Ignored (returns `false`) unless `mac` is unicast and `ip` is in
    /// our subnet, is not our own address and is neither the subnet's
    /// network nor broadcast address. A new neighbor takes a free slot
    /// or evicts the one heard least recently, and is due for a probe
    /// at once: we do not know when smoltcp learned it, so the first
    /// probe sets the clock.
    pub fn heard(&mut self, mac: [u8; MAC_LEN], ip: [u8; IPV4_LEN], now_ms: u64) -> bool {
        if !self.is_neighbor(mac, ip) {
            return false;
        }
        if let Some(e) = self.entries.iter_mut().flatten().find(|e| e.ip == ip) {
            e.mac = mac;
            e.last_heard_ms = now_ms;
            return true;
        }
        let fresh = Entry {
            ip,
            mac,
            last_heard_ms: now_ms,
            last_probe_ms: None,
        };
        let slot = match self.entries.iter().position(Option::is_none) {
            Some(free) => free,
            None => self.least_recently_heard(),
        };
        if let Some(s) = self.entries.get_mut(slot) {
            *s = Some(fresh);
        }
        true
    }

    /// The first live neighbor whose re-confirmation is due at `now_ms`.
    ///
    /// A neighbor is due if it was heard within [`ACTIVE_WINDOW_MS`] and
    /// was never probed, or was last probed [`REFRESH_INTERVAL_MS`] ago
    /// or more. Does not change the schedule: call
    /// [`probed`](Self::probed) once the request is actually handed to
    /// the NIC, so a full TX ring retries on the next poll.
    pub fn due(&self, now_ms: u64) -> Option<Probe> {
        self.entries.iter().flatten().find_map(|e| {
            let live = now_ms.saturating_sub(e.last_heard_ms) < ACTIVE_WINDOW_MS;
            let stale = match e.last_probe_ms {
                None => true,
                Some(t) => now_ms.saturating_sub(t) >= REFRESH_INTERVAL_MS,
            };
            (live && stale).then_some(Probe {
                mac: e.mac,
                ip: e.ip,
            })
        })
    }

    /// Record that the probe for `ip` was transmitted at `now_ms`.
    /// Unknown `ip`: no effect.
    pub fn probed(&mut self, ip: [u8; IPV4_LEN], now_ms: u64) {
        if let Some(e) = self.entries.iter_mut().flatten().find(|e| e.ip == ip) {
            e.last_probe_ms = Some(now_ms);
        }
    }

    fn is_neighbor(&self, mac: [u8; MAC_LEN], ip: [u8; IPV4_LEN]) -> bool {
        let ours = u32::from_be_bytes(self.our_ip);
        let theirs = u32::from_be_bytes(ip);
        let host_bits = !self.netmask;
        mac[0] & MAC_GROUP_BIT == 0
            && theirs & self.netmask == ours & self.netmask
            && theirs != ours
            && theirs & host_bits != 0
            && theirs & host_bits != host_bits
    }

    fn least_recently_heard(&self) -> usize {
        let mut oldest = 0;
        let mut oldest_ms = u64::MAX;
        for (i, e) in self.entries.iter().enumerate() {
            if let Some(e) = e {
                if e.last_heard_ms < oldest_ms {
                    oldest = i;
                    oldest_ms = e.last_heard_ms;
                }
            }
        }
        oldest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OURS: [u8; 4] = [192, 168, 50, 10];
    const MAC_A: [u8; 6] = [0x02, 0, 0, 0, 0, 0xA];
    const IP_A: [u8; 4] = [192, 168, 50, 102];
    const MAC_B: [u8; 6] = [0x02, 0, 0, 0, 0, 0xB];
    const IP_B: [u8; 4] = [192, 168, 50, 103];

    fn schedule() -> NeighborRefresh<2> {
        NeighborRefresh::new(OURS, 24)
    }

    fn frame(mac: [u8; 6], ip: [u8; 4], ethertype: [u8; 2], version: u8) -> [u8; 34] {
        let mut f = [0u8; 34];
        f[6..12].copy_from_slice(&mac);
        f[12..14].copy_from_slice(&ethertype);
        f[14] = version << 4 | 5;
        f[26..30].copy_from_slice(&ip);
        f
    }

    #[test]
    fn parses_the_sender_of_an_ipv4_frame() {
        let f = frame(MAC_A, IP_A, [0x08, 0x00], 4);
        assert_eq!(ipv4_sender(&f), Some((MAC_A, IP_A)));
    }

    #[test]
    fn rejects_frames_that_are_not_ipv4() {
        assert_eq!(
            ipv4_sender(&frame(MAC_A, IP_A, [0x08, 0x06], 4)),
            None,
            "ARP"
        );
        assert_eq!(
            ipv4_sender(&frame(MAC_A, IP_A, [0x86, 0xDD], 6)),
            None,
            "IPv6"
        );
        assert_eq!(
            ipv4_sender(&frame(MAC_A, IP_A, [0x08, 0x00], 6)),
            None,
            "bad version"
        );
        assert_eq!(
            ipv4_sender(&frame(MAC_A, IP_A, [0x08, 0x00], 4)[..33]),
            None,
            "short"
        );
        assert_eq!(ipv4_sender(&[]), None, "empty");
    }

    /// The PM-77 timeline: a ping every second for 200 s. The neighbor
    /// is probed at once and then every 30 s, so smoltcp's 60 s entry is
    /// always refilled before it expires.
    #[test]
    fn a_live_neighbor_is_probed_at_once_then_every_interval() {
        let mut s = schedule();
        let mut probes = [0u64; 8];
        let mut n = 0;
        for t in (5_000..205_000).step_by(1_000) {
            assert!(s.heard(MAC_A, IP_A, t));
            if let Some(p) = s.due(t) {
                assert_eq!(
                    p,
                    Probe {
                        mac: MAC_A,
                        ip: IP_A
                    }
                );
                s.probed(p.ip, t);
                probes[n] = t;
                n += 1;
            }
        }
        assert_eq!(
            &probes[..n],
            &[5_000, 35_000, 65_000, 95_000, 125_000, 155_000, 185_000]
        );
        // Never more than the interval between confirmations, which is
        // well inside smoltcp's 60 s lifetime.
        assert!(probes[..n]
            .windows(2)
            .all(|w| w[1] - w[0] == REFRESH_INTERVAL_MS));
    }

    #[test]
    fn nothing_is_due_until_the_interval_passes() {
        let mut s = schedule();
        s.heard(MAC_A, IP_A, 0);
        s.probed(IP_A, 0);
        assert_eq!(s.due(REFRESH_INTERVAL_MS - 1), None);
        assert!(s.due(REFRESH_INTERVAL_MS).is_some());
    }

    #[test]
    fn an_unsent_probe_stays_due() {
        let mut s = schedule();
        s.heard(MAC_A, IP_A, 0);
        assert!(s.due(0).is_some());
        // TX ring full: `probed` not called, so it is still due.
        assert!(s.due(1).is_some());
    }

    #[test]
    fn a_silent_neighbor_is_no_longer_probed() {
        let mut s = schedule();
        s.heard(MAC_A, IP_A, 0);
        s.probed(IP_A, 0);
        assert_eq!(s.due(ACTIVE_WINDOW_MS), None, "silent for the whole window");
        s.heard(MAC_A, IP_A, ACTIVE_WINDOW_MS + 1);
        assert!(s.due(ACTIVE_WINDOW_MS + 1).is_some(), "talking again");
    }

    #[test]
    fn a_new_mac_for_the_same_ip_replaces_the_old_one() {
        let mut s = schedule();
        s.heard(MAC_A, IP_A, 0);
        s.heard(MAC_B, IP_A, 1);
        assert_eq!(
            s.due(1),
            Some(Probe {
                mac: MAC_B,
                ip: IP_A
            })
        );
    }

    /// Adversarial: everything that is not a unicast neighbor in our
    /// subnet is refused, whatever the frame claims.
    #[test]
    fn refuses_senders_that_are_not_neighbors() {
        let mut s = schedule();
        assert!(!s.heard(MAC_A, [192, 168, 51, 102], 0), "other subnet");
        assert!(!s.heard(MAC_A, OURS, 0), "our own address");
        assert!(!s.heard(MAC_A, [192, 168, 50, 0], 0), "network address");
        assert!(!s.heard(MAC_A, [192, 168, 50, 255], 0), "subnet broadcast");
        assert!(!s.heard([0xFF; 6], IP_A, 0), "broadcast MAC");
        assert!(!s.heard([0x01, 0, 0x5E, 0, 0, 1], IP_A, 0), "multicast MAC");
        assert_eq!(s.due(0), None);
    }

    /// Adversarial: a flood of spoofed senders cannot grow the table or
    /// the probe rate; it only evicts the neighbor heard least recently.
    #[test]
    fn a_flood_of_senders_stays_bounded() {
        let mut s = schedule();
        for host in 1..=200u8 {
            if host == 10 {
                continue;
            }
            s.heard(MAC_A, [192, 168, 50, host], u64::from(host));
        }
        let mut sent = 0;
        while let Some(p) = s.due(1_000) {
            s.probed(p.ip, 1_000);
            sent += 1;
        }
        assert_eq!(sent, 2, "at most N probes per interval");
        // The two survivors are the two heard most recently.
        s.heard(MAC_B, IP_B, 1_001);
        assert_eq!(
            s.due(1_001),
            Some(Probe {
                mac: MAC_B,
                ip: IP_B
            })
        );
    }

    #[test]
    fn prefix_edges_do_not_panic() {
        let mut all = NeighborRefresh::<1>::new(OURS, 0);
        assert!(
            all.heard(MAC_A, [10, 0, 0, 1], 0),
            "/0: every host is local"
        );
        let mut one = NeighborRefresh::<1>::new(OURS, 32);
        assert!(!one.heard(MAC_A, IP_A, 0), "/32: no neighbors");
        let mut over = NeighborRefresh::<1>::new(OURS, 40);
        assert!(!over.heard(MAC_A, IP_A, 0), "> 32 is treated as /32");
    }

    #[test]
    fn a_clock_that_goes_backwards_does_not_panic() {
        let mut s = schedule();
        s.heard(MAC_A, IP_A, 10_000);
        s.probed(IP_A, 10_000);
        assert_eq!(s.due(0), None);
    }
}
