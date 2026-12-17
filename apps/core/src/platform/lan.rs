use super::{Lan, Network};
use fesen_acl::{Range, valid_target_ip};
use serde::{Deserialize, Serialize};
use std::{cmp::Reverse, net::Ipv4Addr};

// Only the gateway identity and route class survive a handover. Interface
// numbers and DHCP addresses are meaningful within one sample only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LanKey {
    gateway: Ipv4Addr,
    mac: [u8; 6],
    default_route: bool,
}

fn consensus<T: PartialEq>(mut values: impl Iterator<Item = Option<T>>) -> Option<T> {
    let first = values.next()??;
    values
        .all(|item| item.as_ref() == Some(&first))
        .then_some(first)
}

impl Lan {
    fn key(&self, default_route: bool) -> Option<LanKey> {
        let mut mac = [0; 6];
        hex::decode_to_slice(self.mac.as_ref()?, &mut mac).ok()?;
        (self.index != 0
            && !self.addresses.is_empty()
            && valid_target_ip(self.gateway)
            && mac != [0; 6]
            && mac[0] & 1 == 0)
            .then_some(LanKey {
                gateway: self.gateway,
                mac,
                default_route,
            })
    }
}

impl Network {
    pub(super) fn same_gateways(&self, other: &Self) -> bool {
        if self.lans.is_empty() && other.lans.is_empty() {
            return Self::same_marker(&self.marker, &other.marker);
        }
        // A late neighbor entry on one interface must not reset other paths.
        self.marker.split('/').next() == other.marker.split('/').next()
            && (self.marker == other.marker || self.lans != other.lans)
            && self.lans.len() == other.lans.len()
            && self.lans.iter().zip(&other.lans).all(|(a, b)| {
                a.index == b.index
                    && a.gateway == b.gateway
                    && a.addresses == b.addresses
                    && (a.mac.is_none() || b.mac.is_none() || a.mac == b.mac)
            })
    }

    fn target_lan(&self, ip: Ipv4Addr) -> Option<LanKey> {
        if self.addresses.contains(&ip) {
            return consensus(
                self.lans
                    .iter()
                    .filter(|l| l.addresses.contains(&ip))
                    .map(|l| l.key(false)),
            );
        }
        let candidates = self
            .routes
            .iter()
            .filter(|r| (r.cidr.prefix == 0 || r.cidr.prefix >= 8) && r.cidr.range().contains(ip));
        let rank = |r: &super::Underlay| (r.cidr.prefix, Reverse(r.metric));
        let best = candidates.clone().map(rank).max()?;
        consensus(candidates.filter(|r| rank(r) == best).map(|r| {
            consensus(
                self.lans
                    .iter()
                    .filter(|l| l.index == r.index)
                    .map(|l| l.key(r.cidr.prefix == 0)),
            )
        }))
    }

    pub(crate) fn share_lan(&self, ranges: &[Range<Ipv4Addr>]) -> Option<LanKey> {
        let first = self.target_lan(ranges.first()?.start)?;
        for (i, range) in ranges.iter().enumerate() {
            if i != 0 && self.target_lan(range.start)? != first {
                return None;
            }
            if range.start == range.end {
                continue;
            }
            // Check only boundaries at which the best route can change.
            for route in &self.routes {
                let span = route.cidr.range();
                let after = Ipv4Addr::from(u32::from(span.end).saturating_add(1));
                for ip in [span.start, after] {
                    if ip > range.start && range.contains(ip) && self.target_lan(ip)? != first {
                        return None;
                    }
                }
            }
        }
        Some(first)
    }
}
