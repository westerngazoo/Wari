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
//! until filtered:
//!
//! - Only frames addressed **to us** count: our MAC as the Ethernet
//!   destination and our IP as the IPv4 destination. The VF2's GMAC
//!   runs promiscuous, and multicast (mDNS, SSDP) reaches every host;
//!   probing those senders would fill smoltcp's 4-entry neighbor cache
//!   with hosts that never talk to us and evict the one that does —
//!   the very loss this fixes.
//! - Only unicast senders in our own subnet, other than ourselves and
//!   the subnet's network and broadcast addresses, are recorded.
//! - The table holds at most `N` neighbors, and probes are spaced at
//!   least [`REFRESH_INTERVAL_MS`]` / N` apart whatever the input, so a
//!   flood of spoofed senders cannot grow memory or the probe rate
//!   past `N` per interval.
//!
//! A host on the LAN can still forge a frame with a neighbor's IP and
//! its own MAC, redirecting that neighbor's next probe to itself. That
//! is no new capability: smoltcp already accepts any ARP reply aimed at
//! us, which poisons the cache directly.
//!
//! # What this does not fix
//!
//! A neighbor that falls silent for longer than smoltcp's lifetime is
//! forgotten, and the first reply after it speaks again is still
//! dropped while smoltcp resolves it. That is smoltcp's missing
//! pending-packet queue, out of scope here.

use crate::{IPV4_LEN, MAC_LEN};

/// How often a live neighbor is re-confirmed, in milliseconds.
///
/// A third of smoltcp 0.11's 60 s `ENTRY_LIFETIME`. A reply to the
/// probe at `P` keeps the entry until about `P + 60 s`; if the probe at
/// `P + 20 s` or its reply is lost, the one at `P + 40 s` still refills
/// it with a full interval to spare. (Half the lifetime would leave no
/// margin at all for one lost probe.)
pub const REFRESH_INTERVAL_MS: u64 = 20_000;

/// A neighbor silent for this long is no longer re-confirmed, in
/// milliseconds: equal to smoltcp's lifetime, past which its entry
/// would have been forgotten anyway. Probing a host that stopped
/// talking to us would be noise on the network.
pub const ACTIVE_WINDOW_MS: u64 = 60_000;

/// Bytes of Ethernet header before the IPv4 header.
const ETH_HEADER_LEN: usize = 14;
/// Offset of the EtherType within the Ethernet header.
const OFF_ETHERTYPE: usize = 12;
/// Offset of the destination MAC within the Ethernet header.
const OFF_DST_MAC: usize = 0;
/// Offset of the source MAC within the Ethernet header.
const OFF_SRC_MAC: usize = 6;
/// Minimum IPv4 header length (IHL = 5).
const IPV4_MIN_HEADER_LEN: usize = 20;
/// Offset of the source address within the IPv4 header.
const OFF_IPV4_SRC: usize = 12;
/// Offset of the destination address within the IPv4 header.
const OFF_IPV4_DST: usize = 16;
/// EtherType of IPv4.
const ETHERTYPE_IPV4: [u8; 2] = [0x08, 0x00];
/// IPv4 version nibble.
const IPV4_VERSION: u8 = 4;
/// Group bit of the first MAC octet (IEEE 802: 1 = multicast/broadcast).
const MAC_GROUP_BIT: u8 = 0x01;

/// The sender of an IPv4-over-Ethernet frame **addressed to us**:
/// `(source MAC, source IP)`.
///
/// # Postconditions
///
/// `Some` only for a frame long enough to hold an Ethernet header and a
/// minimal IPv4 header, with EtherType IPv4, IP version 4, Ethernet
/// destination `our_mac` and IPv4 destination `our_ip`. The sender
/// addresses are not trusted here; [`NeighborRefresh::heard`] filters
/// them.
///
/// # Errors
///
/// `None` for anything else: short, ARP, IPv6, malformed, broadcast or
/// multicast, or unicast to another host (seen in promiscuous mode).
///
/// # Example
///
/// ```
/// use wari_net_wire::neighbor::ipv4_sender;
/// let (us_mac, us_ip) = ([2, 0, 0, 0, 0, 1], [10, 0, 0, 1]);
/// let mut f = [0u8; 34];
/// f[0..6].copy_from_slice(&us_mac);
/// f[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 7]);
/// f[12..14].copy_from_slice(&[0x08, 0x00]);
/// f[14] = 0x45;
/// f[26..30].copy_from_slice(&[10, 0, 0, 7]);
/// f[30..34].copy_from_slice(&us_ip);
/// assert_eq!(ipv4_sender(&f, us_mac, us_ip), Some(([2, 0, 0, 0, 0, 7], [10, 0, 0, 7])));
/// assert_eq!(ipv4_sender(&f[..33], us_mac, us_ip), None);
/// assert_eq!(ipv4_sender(&f, [0xFF; 6], us_ip), None, "not to us");
/// ```
pub fn ipv4_sender(
    frame: &[u8],
    our_mac: [u8; MAC_LEN],
    our_ip: [u8; IPV4_LEN],
) -> Option<([u8; MAC_LEN], [u8; IPV4_LEN])> {
    let dst_ip = ETH_HEADER_LEN + OFF_IPV4_DST;
    if frame.len() < ETH_HEADER_LEN + IPV4_MIN_HEADER_LEN
        || frame[OFF_ETHERTYPE..OFF_ETHERTYPE + 2] != ETHERTYPE_IPV4
        || frame[ETH_HEADER_LEN] >> 4 != IPV4_VERSION
        || frame[OFF_DST_MAC..OFF_DST_MAC + MAC_LEN] != our_mac
        || frame[dst_ip..dst_ip + IPV4_LEN] != our_ip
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
/// [`heard`](Self::heard) filter; two probes are never less than
/// [`Self::MIN_PROBE_GAP_MS`] apart.
#[derive(Debug)]
pub struct NeighborRefresh<const N: usize> {
    our_ip: [u8; IPV4_LEN],
    netmask: u32,
    entries: [Option<Entry>; N],
    /// When the last probe of any neighbor went out.
    last_any_probe_ms: Option<u64>,
}

impl<const N: usize> NeighborRefresh<N> {
    /// Minimum spacing between any two probes, in milliseconds: the
    /// interval shared among the `N` slots, so the table never emits
    /// more than `N` probes per [`REFRESH_INTERVAL_MS`], even when a
    /// flood replaces its entries faster than that.
    pub const MIN_PROBE_GAP_MS: u64 = if N == 0 {
        REFRESH_INTERVAL_MS
    } else {
        REFRESH_INTERVAL_MS / N as u64
    };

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
            last_any_probe_ms: None,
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
    /// or more, and no probe at all went out in the last
    /// [`Self::MIN_PROBE_GAP_MS`]. Does not change the schedule: call
    /// [`probed`](Self::probed) once the request is actually handed to
    /// the NIC, so a full TX ring retries on the next poll.
    pub fn due(&self, now_ms: u64) -> Option<Probe> {
        if let Some(t) = self.last_any_probe_ms {
            if now_ms.saturating_sub(t) < Self::MIN_PROBE_GAP_MS {
                return None;
            }
        }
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
    /// Unknown `ip`: no effect on any entry, but the spacing still
    /// counts it (a frame did go out).
    pub fn probed(&mut self, ip: [u8; IPV4_LEN], now_ms: u64) {
        self.last_any_probe_ms = Some(now_ms);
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
    const OUR_MAC: [u8; 6] = [0x6C, 0xCF, 0x39, 0, 0x40, 0x85];
    const MAC_A: [u8; 6] = [0x02, 0, 0, 0, 0, 0xA];
    const IP_A: [u8; 4] = [192, 168, 50, 102];
    const MAC_B: [u8; 6] = [0x02, 0, 0, 0, 0, 0xB];
    const IP_B: [u8; 4] = [192, 168, 50, 103];

    fn schedule() -> NeighborRefresh<2> {
        NeighborRefresh::new(OURS, 24)
    }

    /// An IPv4 frame from `mac`/`ip` to `dst_mac`/`dst_ip`.
    fn frame_to(mac: [u8; 6], ip: [u8; 4], dst_mac: [u8; 6], dst_ip: [u8; 4]) -> [u8; 34] {
        let mut f = [0u8; 34];
        f[0..6].copy_from_slice(&dst_mac);
        f[6..12].copy_from_slice(&mac);
        f[12..14].copy_from_slice(&[0x08, 0x00]);
        f[14] = 0x45;
        f[26..30].copy_from_slice(&ip);
        f[30..34].copy_from_slice(&dst_ip);
        f
    }

    fn sender(f: &[u8]) -> Option<([u8; 6], [u8; 4])> {
        ipv4_sender(f, OUR_MAC, OURS)
    }

    #[test]
    fn parses_the_sender_of_an_ipv4_frame_to_us() {
        let f = frame_to(MAC_A, IP_A, OUR_MAC, OURS);
        assert_eq!(sender(&f), Some((MAC_A, IP_A)));
    }

    #[test]
    fn rejects_frames_that_are_not_ipv4() {
        let ok = frame_to(MAC_A, IP_A, OUR_MAC, OURS);
        let mut arp = ok;
        arp[12..14].copy_from_slice(&[0x08, 0x06]);
        assert_eq!(sender(&arp), None, "ARP");
        let mut v6 = ok;
        v6[12..14].copy_from_slice(&[0x86, 0xDD]);
        assert_eq!(sender(&v6), None, "IPv6");
        let mut bad = ok;
        bad[14] = 0x65;
        assert_eq!(sender(&bad), None, "bad version");
        assert_eq!(sender(&ok[..33]), None, "short");
        assert_eq!(sender(&[]), None, "empty");
    }

    /// Adversarial (review of PM-77): frames not addressed to us must
    /// not make their sender a neighbor — multicast and broadcast reach
    /// every host, and the VF2's GMAC is promiscuous.
    #[test]
    fn rejects_frames_not_addressed_to_us() {
        let other_mac = [0x02, 0, 0, 0, 0, 0xC];
        let cases = [
            (frame_to(MAC_A, IP_A, [0xFF; 6], OURS), "broadcast MAC"),
            (
                frame_to(MAC_A, IP_A, [0x01, 0, 0x5E, 0, 0, 0xFB], [224, 0, 0, 251]),
                "mDNS multicast",
            ),
            (
                frame_to(MAC_A, IP_A, other_mac, [192, 168, 50, 103]),
                "unicast to another host (promiscuous)",
            ),
            (
                frame_to(MAC_A, IP_A, OUR_MAC, [192, 168, 50, 255]),
                "subnet broadcast IP",
            ),
            (
                frame_to(MAC_A, IP_A, OUR_MAC, [192, 168, 50, 11]),
                "another host's IP",
            ),
        ];
        for (f, why) in cases {
            assert_eq!(sender(&f), None, "{why}");
        }
    }

    /// The PM-77 timeline: a ping every second for 200 s. The neighbor
    /// is probed at once and then every 20 s, so smoltcp's 60 s entry is
    /// always refilled before it expires.
    #[test]
    fn a_live_neighbor_is_probed_at_once_then_every_interval() {
        let mut s = schedule();
        let mut probes = [0u64; 16];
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
            &[5_000, 25_000, 45_000, 65_000, 85_000, 105_000, 125_000, 145_000, 165_000, 185_000]
        );
        assert!(probes[..n]
            .windows(2)
            .all(|w| w[1] - w[0] == REFRESH_INTERVAL_MS));
    }

    /// One lost probe (or reply) still leaves the entry refilled before
    /// smoltcp's 60 s lifetime runs out.
    #[test]
    fn one_lost_probe_still_refills_in_time() {
        const SMOLTCP_LIFETIME_MS: u64 = 60_000;
        let refilled_at = 0;
        let lost = refilled_at + REFRESH_INTERVAL_MS;
        let next = lost + REFRESH_INTERVAL_MS;
        assert!(next < refilled_at + SMOLTCP_LIFETIME_MS);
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

    #[test]
    fn probing_an_unknown_ip_changes_no_entry_but_counts_for_spacing() {
        let mut s = schedule();
        s.heard(MAC_A, IP_A, 0);
        s.probed(IP_B, 0);
        assert_eq!(s.due(0), None, "spacing counts the frame that went out");
        let gap = NeighborRefresh::<2>::MIN_PROBE_GAP_MS;
        assert_eq!(
            s.due(gap),
            Some(Probe {
                mac: MAC_A,
                ip: IP_A
            }),
            "A untouched"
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

    /// Adversarial (review of PM-77): a flood that brings a fresh
    /// spoofed sender on every poll, interleaved with the probes, still
    /// gets at most N probes per interval.
    #[test]
    fn a_rotating_flood_cannot_raise_the_probe_rate() {
        let mut s = schedule();
        let mut sent = 0;
        let mut host = 1u8;
        for t in (0..REFRESH_INTERVAL_MS).step_by(10) {
            host = if host >= 254 { 1 } else { host + 1 };
            if host == 10 {
                continue;
            }
            s.heard(MAC_A, [192, 168, 50, host], t);
            if let Some(p) = s.due(t) {
                s.probed(p.ip, t);
                sent += 1;
            }
        }
        assert_eq!(sent, 2, "N = 2 probes per interval, not one per poll");
    }

    /// Adversarial: a flood cannot grow the table; it only evicts the
    /// neighbor heard least recently.
    #[test]
    fn a_flood_of_senders_stays_bounded() {
        let mut s = schedule();
        for host in 1..=200u8 {
            if host == 10 {
                continue;
            }
            s.heard(MAC_A, [192, 168, 50, host], u64::from(host));
        }
        s.heard(MAC_B, IP_B, 1_000);
        // IP_B evicted the older of the two survivors (.199), so .200 and
        // IP_B remain; nothing else does.
        let gap = NeighborRefresh::<2>::MIN_PROBE_GAP_MS;
        let mut seen = [[0u8; 4]; 4];
        let mut n = 0;
        let mut t = 1_000;
        // One interval: each survivor is probed once.
        while t < 1_000 + REFRESH_INTERVAL_MS {
            if let Some(p) = s.due(t) {
                s.probed(p.ip, t);
                seen[n] = p.ip;
                n += 1;
            }
            t += gap;
        }
        assert_eq!(n, 2);
        assert!(seen[..n].contains(&IP_B));
        assert!(seen[..n].contains(&[192, 168, 50, 200]));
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
