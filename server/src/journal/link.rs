//! How fast this server's own way into the home network is. A film can be ready here and still
//! stop on the TV when the cable carries less than a heavy scene needs, and nothing else in the
//! Journal would show it.

use std::net::{IpAddr, Ipv4Addr};

/// What the network card towards `peer` agreed on with the router, in Mbps. None when the system
/// doesn't say (Wi-Fi, a tunnel, this computer itself, or not Linux).
pub fn mbps_towards(peer: IpAddr) -> Option<u32> {
    let peer = match peer {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => v6.to_ipv4_mapped()?,
    };
    if peer.is_loopback() {
        return None;
    }
    let routes = std::fs::read_to_string("/proc/net/route").ok()?;
    let card = card_towards(peer, &routes)?;
    let speed = std::fs::read_to_string(format!("/sys/class/net/{card}/speed")).ok()?;
    speed.trim().parse().ok().filter(|mbps| *mbps > 0)
}

/// The card of the closest route to `peer`. The table's addresses are in hex, last byte first.
fn card_towards(peer: Ipv4Addr, routes: &str) -> Option<&str> {
    let peer = u32::from_le_bytes(peer.octets());
    let route = |line: &'_ str| {
        let mut fields = line.split_whitespace().skip(1);
        let net = u32::from_str_radix(fields.next()?, 16).ok()?;
        let mask = u32::from_str_radix(fields.nth(5)?, 16).ok()?;
        (peer & mask == net).then_some(mask.count_ones())
    };
    let lines = routes.lines().skip(1);
    let (_, line) = lines
        .filter_map(|line| Some((route(line)?, line)))
        .max_by_key(|(close, _)| *close)?;
    line.split_whitespace().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_closest_route_names_the_card() {
        let routes =
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            eth0\t00000000\t0100000A\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
            eth1\t0000000A\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        let towards = |ip: [u8; 4]| card_towards(ip.into(), routes);
        assert_eq!(towards([10, 0, 0, 7]), Some("eth1"));
        assert_eq!(towards([192, 0, 2, 1]), Some("eth0"));
        assert_eq!(card_towards([10, 0, 0, 7].into(), "Iface\n"), None);
    }
}
