//! Which addresses devices elsewhere can dial.

use std::net::{Ipv4Addr, SocketAddr};

/// Whether devices anywhere on the internet can address `ip`: it is not
/// private, shared (carrier-grade NAT), loopback, link-local, or reserved for
/// some other use.
pub(crate) fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        // Shared address space (RFC 6598): an ISP's carrier-grade NAT.
        || (a == 100 && (b & 0xc0) == 64)
        || (a == 192 && b == 0 && c == 0)
        // Benchmarking (RFC 2544).
        || (a == 198 && (b & 0xfe) == 18)
        || a >= 240)
}

/// Whether `addr` is an IPv4 address devices anywhere can dial.
pub(crate) fn is_public(addr: &SocketAddr) -> bool {
    matches!(addr, SocketAddr::V4(v4) if is_public_v4(*v4.ip()))
}

/// Whether devices elsewhere might dial `addr`: a public IPv4 address, or a
/// global IPv6 one, which a router's firewall may or may not let through.
pub(crate) fn is_global(addr: &SocketAddr) -> bool {
    match addr {
        SocketAddr::V4(v4) => is_public_v4(*v4.ip()),
        SocketAddr::V6(v6) => {
            let [first, second, ..] = v6.ip().segments();
            // Global unicast is 2000::/3; 2001:db8::/32 is for documentation.
            first & 0xe000 == 0x2000 && !(first == 0x2001 && second == 0x0db8)
        }
    }
}
