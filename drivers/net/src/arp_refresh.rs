// SPDX-License-Identifier: AGPL-3.0-only
//! Keeps smoltcp's neighbor cache alive under live traffic (PM-77):
//! the glue that feeds received frames to the pure schedule in
//! `wari_net_wire::neighbor` and transmits the ARP probes it asks for.
//!
//! The schedule, the defect and the prior art (lwIP's re-request before
//! expiry, Linux's NUD) are documented in `wari_net_wire::neighbor`.
//! This file only does I/O: an [`Observed`] `Device` adapter that shows
//! every received frame to the schedule before smoltcp sees it, and
//! [`send_due_probe`], which puts at most one probe on the wire per poll.
//!
//! Platform-independent: it wraps whichever `NicDevice` the build has
//! (VirtIO on QEMU, GMAC on the VF2) through smoltcp's `Device` trait.

use smoltcp::phy::{Device, DeviceCapabilities, RxToken, TxToken};
use smoltcp::time::Instant;
use wari_net_wire::neighbor::{ipv4_sender, NeighborRefresh};
use wari_net_wire::{arp_request, ARP_FRAME_LEN, IPV4_LEN, MAC_LEN};

/// Neighbors kept alive at once. The demo network has one peer (the
/// operator's Mac) plus the router; four leaves room without letting a
/// spoofed flood raise the probe rate past four frames per interval.
pub const NEIGHBORS: usize = 4;

/// The schedule type the driver keeps in its single static.
pub type Schedule = NeighborRefresh<NEIGHBORS>;

/// A `Device` that behaves exactly like `inner`, except that the sender
/// of every received IPv4 frame addressed to `our_mac`/`our_ip` is
/// recorded in `schedule` first.
///
/// The frame reaches smoltcp unchanged; this adapter only reads it.
pub struct Observed<'d, D: Device> {
    /// The platform NIC.
    pub inner: &'d mut D,
    /// Where senders are recorded.
    pub schedule: &'d mut Schedule,
    /// The poll's clock, the same one smoltcp sees.
    pub now_ms: u64,
    /// Our interface MAC: only frames sent to it count.
    pub our_mac: [u8; MAC_LEN],
    /// Our interface IP: only frames sent to it count.
    pub our_ip: [u8; IPV4_LEN],
}

impl<'d, D: Device> Device for Observed<'d, D> {
    type RxToken<'a>
        = ObservedRx<'a, D::RxToken<'a>>
    where
        Self: 'a;
    type TxToken<'a>
        = D::TxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let (rx, tx) = self.inner.receive(timestamp)?;
        let rx = ObservedRx {
            inner: rx,
            schedule: self.schedule,
            now_ms: self.now_ms,
            our_mac: self.our_mac,
            our_ip: self.our_ip,
        };
        Some((rx, tx))
    }

    fn transmit(&mut self, timestamp: Instant) -> Option<Self::TxToken<'_>> {
        self.inner.transmit(timestamp)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.inner.capabilities()
    }
}

/// The receive token of [`Observed`].
pub struct ObservedRx<'a, R: RxToken> {
    inner: R,
    schedule: &'a mut Schedule,
    now_ms: u64,
    our_mac: [u8; MAC_LEN],
    our_ip: [u8; IPV4_LEN],
}

impl<'a, R: RxToken> RxToken for ObservedRx<'a, R> {
    fn consume<T, F>(self, f: F) -> T
    where
        F: FnOnce(&mut [u8]) -> T,
    {
        let Self {
            inner,
            schedule,
            now_ms,
            our_mac,
            our_ip,
        } = self;
        inner.consume(|frame| {
            if let Some((mac, ip)) = ipv4_sender(frame, our_mac, our_ip) {
                schedule.heard(mac, ip, now_ms);
            }
            f(frame)
        })
    }
}

/// Transmit the probe the schedule says is due, if any.
///
/// At most one frame per call. If the NIC has no TX buffer free the
/// probe is not marked as sent and goes out on a later poll.
///
/// Returns `true` if a probe was handed to the NIC.
pub fn send_due_probe<D: Device>(
    device: &mut D,
    schedule: &mut Schedule,
    mac: [u8; MAC_LEN],
    ip: [u8; IPV4_LEN],
    now_ms: u64,
) -> bool {
    let Some(probe) = schedule.due(now_ms) else {
        return false;
    };
    let Some(tx) = device.transmit(Instant::from_millis(now_ms as i64)) else {
        return false;
    };
    let frame = arp_request(mac, ip, probe.mac, probe.ip);
    tx.consume(ARP_FRAME_LEN, |buf| {
        // A token may hand back a shorter buffer (a scratch buffer when
        // the real one is in flight); copy what fits, never panic.
        let n = buf.len().min(frame.len());
        buf[..n].copy_from_slice(&frame[..n]);
    });
    schedule.probed(probe.ip, now_ms);
    true
}
