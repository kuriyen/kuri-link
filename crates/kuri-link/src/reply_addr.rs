//! Which of its addresses a Fuchsia device can be dialed at.
//!
//! Fuchsia's netstack sends a UDP datagram from the source address its routes
//! choose, whatever source the socket asks for, so a reply leaves from that
//! address and not from the one the request came to. A QUIC handshake begun
//! on any other address of the same family never completes: the peer hears
//! back from an address it did not dial. A device has such addresses when two
//! interfaces share a network, Ethernet and WiFi on the same router, and
//! whenever an interface has a temporary IPv6 address beside its stable one,
//! since the netstack prefers the temporary one.
//!
//! So on Fuchsia a node bound to every interface leaves out of what it
//! publishes, in its address and so its tickets, in the address updates it
//! sends the clients it serves, in the public address it reports reaching,
//! and through mDNS, each address of the device's own that the netstack would
//! not send from to that address's own network. What the netstack would do is
//! found by connecting a UDP socket, which picks a route and a source without
//! sending anything, to a neighbour of the address: the address with one or
//! both of its last two bits flipped, and not one of the device's own. It is
//! found again each time iroh publishes, as iroh does when the node's
//! addresses change.
//!
//! Kept as they are: relay addresses; addresses that are not the device's
//! own, such as the public address a router forwards to it; IPv6 link-local
//! addresses, which cannot be bound or reached without the scope an address
//! here does not carry, so are never found to be the device's own; an address
//! none of whose neighbours the netstack routes to; and every address of a
//! family the node is bound to one address of, since a socket bound to an
//! address sends from it.
//!
//! What this cannot reach: iroh itself offers every address to the peers it
//! is connected to, as candidates for QUIC NAT traversal. A peer that tries
//! one of the others finds no path there and keeps the paths it has.

use std::{
    borrow::Cow,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
};

use iroh::{address_lookup::AddrFilter, EndpointAddr, TransportAddr};

/// The filter iroh applies before publishing through mDNS, for a node bound
/// as `bound` says.
pub(crate) fn addr_filter(bound: Wildcard) -> AddrFilter {
    AddrFilter::new(move |addrs| Cow::Owned(keep(addrs, bound, &Netstack)))
}

/// `addr` with only the addresses a peer can dial the node at, for a node
/// bound to `sockets`.
pub(crate) fn dialable(mut addr: EndpointAddr, sockets: &[SocketAddr]) -> EndpointAddr {
    let addrs: Vec<_> = addr.addrs.iter().cloned().collect();
    addr.addrs = keep(&addrs, Wildcard::of(sockets), &Netstack)
        .into_iter()
        .collect();
    addr
}

/// The address families whose sockets are bound to every interface: only
/// for these does the netstack choose the source of a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Wildcard {
    pub(crate) v4: bool,
    pub(crate) v6: bool,
}

impl Wildcard {
    /// Of a node bound to `bind`, or when it is `None`, as iroh binds by
    /// default, to every interface of both families.
    pub(crate) fn bound(bind: Option<SocketAddr>) -> Self {
        match bind {
            Some(addr) => Self::of(&[addr]),
            None => Wildcard { v4: true, v6: true },
        }
    }

    /// Of a node bound to `sockets`.
    pub(crate) fn of(sockets: &[SocketAddr]) -> Self {
        let any = |v4: bool| {
            sockets
                .iter()
                .any(|socket| socket.is_ipv4() == v4 && socket.ip().is_unspecified())
        };
        Wildcard {
            v4: any(true),
            v6: any(false),
        }
    }

    fn covers(&self, ip: IpAddr) -> bool {
        if ip.is_ipv4() {
            self.v4
        } else {
            self.v6
        }
    }
}

/// What the netstack would do.
pub(crate) trait Routes {
    /// Whether `ip` is one of the device's own addresses.
    fn is_own(&self, ip: IpAddr) -> bool;
    /// The address the netstack would send to `to` from, or `None` if it has
    /// no route there.
    fn source(&self, to: IpAddr) -> Option<IpAddr>;
}

/// The device's netstack, asked through sockets that send nothing.
struct Netstack;

impl Routes for Netstack {
    fn is_own(&self, ip: IpAddr) -> bool {
        UdpSocket::bind(SocketAddr::new(ip, 0)).is_ok()
    }

    fn source(&self, to: IpAddr) -> Option<IpAddr> {
        let unspecified: IpAddr = match to {
            IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        let socket = UdpSocket::bind(SocketAddr::new(unspecified, 0)).ok()?;
        socket.connect(SocketAddr::new(to, 9)).ok()?;
        Some(socket.local_addr().ok()?.ip())
    }
}

/// `addrs` without the device's own addresses, of the families in `bound`,
/// that the netstack would not send from to their own networks.
pub(crate) fn keep(
    addrs: &[TransportAddr],
    bound: Wildcard,
    routes: &impl Routes,
) -> Vec<TransportAddr> {
    addrs
        .iter()
        .filter(|addr| match addr {
            TransportAddr::Ip(ip) => !bound.covers(ip.ip()) || sends_from(ip.ip(), routes),
            _ => true,
        })
        .cloned()
        .collect()
}

/// Whether the netstack would send from `ip` to `ip`'s own network, or
/// cannot tell: `ip` is not the device's own, or no neighbour is routed.
fn sends_from(ip: IpAddr, routes: &impl Routes) -> bool {
    if !routes.is_own(ip) {
        return true;
    }
    neighbours(ip)
        .filter(|neighbour| !routes.is_own(*neighbour))
        .find_map(|neighbour| routes.source(neighbour))
        .is_none_or(|source| source == ip)
}

/// `ip` with one or both of its last two bits flipped: on its network unless
/// that has fewer than four addresses.
fn neighbours(ip: IpAddr) -> impl Iterator<Item = IpAddr> {
    [1u8, 2, 3].into_iter().map(move |flip| match ip {
        IpAddr::V4(v4) => {
            let mut octets = v4.octets();
            octets[3] ^= flip;
            IpAddr::from(octets)
        }
        IpAddr::V6(v6) => {
            let mut octets = v6.octets();
            octets[15] ^= flip;
            IpAddr::from(octets)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> TransportAddr {
        TransportAddr::Ip(s.parse().unwrap())
    }

    fn relay() -> TransportAddr {
        TransportAddr::Relay("https://relay.example.org".parse().unwrap())
    }

    const EVERY_INTERFACE: Wildcard = Wildcard { v4: true, v6: true };

    /// A device with `own` addresses, whose netstack sends to each network
    /// in `networks` (an address and its prefix length) from the address
    /// paired with it.
    struct Device {
        own: Vec<IpAddr>,
        networks: Vec<(IpAddr, u8, IpAddr)>,
    }

    impl Device {
        fn new(own: &[&str], networks: &[(&str, u8, &str)]) -> Self {
            Device {
                own: own.iter().map(|s| s.parse().unwrap()).collect(),
                networks: networks
                    .iter()
                    .map(|(net, len, from)| (net.parse().unwrap(), *len, from.parse().unwrap()))
                    .collect(),
            }
        }
    }

    fn bits(ip: IpAddr) -> u128 {
        match ip {
            IpAddr::V4(v4) => u32::from(v4).into(),
            IpAddr::V6(v6) => v6.into(),
        }
    }

    impl Routes for Device {
        fn is_own(&self, ip: IpAddr) -> bool {
            self.own.contains(&ip)
        }

        fn source(&self, to: IpAddr) -> Option<IpAddr> {
            // Asked about one of its own addresses, a netstack sends from
            // that address itself.
            if self.is_own(to) {
                return Some(to);
            }
            self.networks.iter().find_map(|(net, len, from)| {
                let width = if net.is_ipv4() { 32 } else { 128 };
                let same = net.is_ipv4() == to.is_ipv4()
                    && (bits(*net) ^ bits(to)) >> (width - u32::from(*len)) == 0;
                same.then_some(*from)
            })
        }
    }

    /// Ethernet and WiFi on one network, each with an IPv4 address and a
    /// stable and a temporary IPv6 address; the routes prefer Ethernet, and
    /// its temporary IPv6 address.
    fn one_network() -> Device {
        Device::new(
            &[
                "192.0.2.56",
                "2001:db8:1::56",
                "2001:db8:1::5656",
                "192.0.2.59",
                "2001:db8:1::59",
                "2001:db8:1::5959",
            ],
            &[
                ("192.0.2.0", 24, "192.0.2.56"),
                ("2001:db8:1::", 64, "2001:db8:1::5656"),
            ],
        )
    }

    fn one_network_addrs() -> Vec<TransportAddr> {
        vec![
            ip("192.0.2.56:7456"),
            ip("192.0.2.59:7456"),
            ip("[2001:db8:1::56]:7456"),
            ip("[2001:db8:1::5656]:7456"),
            ip("[2001:db8:1::59]:7456"),
            ip("[2001:db8:1::5959]:7456"),
            // Forwarded by the router: not the device's own.
            ip("203.0.113.7:7456"),
            relay(),
        ]
    }

    #[test]
    fn keeps_the_addresses_replies_leave_from_and_those_not_the_devices_own() {
        assert_eq!(
            keep(&one_network_addrs(), EVERY_INTERFACE, &one_network()),
            vec![
                ip("192.0.2.56:7456"),
                ip("[2001:db8:1::5656]:7456"),
                ip("203.0.113.7:7456"),
                relay(),
            ],
        );
    }

    #[test]
    fn interfaces_on_different_networks_keep_their_addresses() {
        let device = Device::new(
            &["192.0.2.56", "198.51.100.5"],
            &[
                ("192.0.2.0", 24, "192.0.2.56"),
                ("198.51.100.0", 24, "198.51.100.5"),
            ],
        );
        let addrs = vec![ip("192.0.2.56:7456"), ip("198.51.100.5:7456")];
        assert_eq!(keep(&addrs, EVERY_INTERFACE, &device), addrs);
    }

    #[test]
    fn a_neighbour_of_the_devices_own_is_passed_over() {
        // .57 is the first neighbour of .56, and the device's own: asked
        // about it, a netstack answers from .57 itself.
        let device = Device::new(
            &["192.0.2.56", "192.0.2.57"],
            &[("192.0.2.0", 24, "192.0.2.56")],
        );
        let addrs = vec![ip("192.0.2.56:7456"), ip("192.0.2.57:7456")];
        assert_eq!(
            keep(&addrs, EVERY_INTERFACE, &device),
            vec![ip("192.0.2.56:7456")],
        );
    }

    #[test]
    fn an_address_whose_network_has_no_route_is_kept() {
        let device = Device::new(&["192.0.2.59"], &[]);
        let addrs = vec![ip("192.0.2.59:7456")];
        assert_eq!(keep(&addrs, EVERY_INTERFACE, &device), addrs);
    }

    #[test]
    fn a_family_bound_to_one_address_is_kept() {
        let bound = Wildcard::of(&["192.0.2.59:7456".parse().unwrap()]);
        assert_eq!(
            bound,
            Wildcard {
                v4: false,
                v6: false
            }
        );
        let addrs = vec![ip("192.0.2.59:7456"), relay()];
        assert_eq!(keep(&addrs, bound, &one_network()), addrs);
    }

    #[test]
    fn the_bound_sockets_say_which_families_the_netstack_answers_for() {
        assert_eq!(Wildcard::bound(None), EVERY_INTERFACE);
        assert_eq!(
            Wildcard::bound(Some("0.0.0.0:7456".parse().unwrap())),
            Wildcard {
                v4: true,
                v6: false
            },
        );
        assert_eq!(
            Wildcard::of(&[
                "0.0.0.0:7456".parse().unwrap(),
                "[::]:7456".parse().unwrap()
            ]),
            EVERY_INTERFACE,
        );
    }

    #[test]
    fn the_filter_and_the_address_keep_what_is_not_this_hosts_own() {
        // These are all documentation addresses (RFC 5737, RFC 3849), none
        // of them this host's own, so all are kept.
        let addrs = one_network_addrs();
        let filtered = addr_filter(EVERY_INTERFACE).apply(&addrs).into_owned();
        let mut addr = EndpointAddr::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
        addr.addrs = addrs.iter().cloned().collect();
        let sockets = [
            "0.0.0.0:7456".parse().unwrap(),
            "[::]:7456".parse().unwrap(),
        ];
        let dialed = dialable(addr.clone(), &sockets);
        assert_eq!(filtered, addrs);
        assert_eq!(dialed, addr);
    }

    #[test]
    fn the_netstack_knows_its_own_and_sends_to_loopback_from_loopback() {
        let loopback: IpAddr = Ipv4Addr::LOCALHOST.into();
        assert!(Netstack.is_own(loopback));
        assert!(!Netstack.is_own("192.0.2.1".parse().unwrap()));
        assert!(Netstack
            .source("127.0.0.2".parse().unwrap())
            .is_some_and(|source| source.is_loopback()));
    }
}
