//! Who may talk to us.
//!
//! Inside a home network every address is already trusted by the network itself. A direct
//! connection over the internet is different: the
//! port is reachable by anyone, so only friends whose invitation code we imported (and
//! the friends they introduce to us) are accepted. Everyone else is ignored.
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Mutex,
};

/// Addresses that only exist inside private networks: loopback, home and office LANs,
/// and the shared range (100.64/10) used by carriers and some VPNs.
pub fn is_private_network(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || o[0] == 10
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 100 && (64..=127).contains(&o[1]))
}

/// Private addresses of either family: IPv6 loopback and "unique local" addresses (fc00::/7,
/// the IPv6 counterpart of 192.168.x.x).
pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_private_network(ip),
        IpAddr::V6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xFE00) == 0xFC00,
    }
}

/// An address on the internet that a friend could be reached on. For IPv6 that is the
/// global range 2000::/3 (link-local fe80:: addresses cannot be used without a network
/// interface name, so they are left out).
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_unicast(ip),
        IpAddr::V6(ip) => (ip.segments()[0] & 0xE000) == 0x2000,
    }
}

/// A public address we could plausibly reach a friend on.
pub fn is_public_unicast(ip: Ipv4Addr) -> bool {
    !(ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() || ip.is_loopback()
        || ip.is_link_local() || is_private_network(ip) || ip.octets()[0] == 0)
}

pub struct AddressPolicy {
    /// Private networks are trusted by default. Tests switch this off to behave like the internet.
    lan_trusted: bool,
    /// Exact `ip:port` endpoints of friends (from codes or introduced by friends).
    endpoints: Mutex<HashSet<SocketAddr>>,
    /// Public IPs of friends whose code we imported: their port may differ from the code
    /// when their router picks a new port per destination.
    friend_ips: Mutex<HashSet<IpAddr>>,
    /// Node ids written in imported codes. A packet from a trusted IP on an unknown port
    /// is only accepted when it carries one of these ids.
    friend_ids: Mutex<HashSet<u64>>,
}

impl Default for AddressPolicy {
    fn default() -> Self {
        Self { lan_trusted: true, endpoints: Default::default(), friend_ips: Default::default(), friend_ids: Default::default() }
    }
}

impl AddressPolicy {
    /// Treats every address like an internet address: only explicitly trusted ones pass.
    #[cfg(test)]
    pub fn internet_only() -> Self { Self { lan_trusted: false, ..Self::default() } }

    /// Private networks and exactly the endpoints we trust: no further checks needed.
    pub fn exact(&self, address: SocketAddr) -> bool {
        (self.lan_trusted && is_private_ip(address.ip()))
            || self.endpoints.lock().map(|e| e.contains(&address)).unwrap_or(false)
    }

    /// May a packet from this address be looked at at all?
    pub fn allowed(&self, address: SocketAddr) -> bool {
        if address.port() == 0 { return false; }
        self.exact(address) || self.friend_ips.lock().map(|ips| ips.contains(&address.ip())).unwrap_or(false)
    }

    /// Is this node id one that an imported code announced?
    pub fn id_expected(&self, id: u64) -> bool {
        self.friend_ids.lock().map(|ids| ids.contains(&id)).unwrap_or(false)
    }

    /// Trusts the endpoints from a friend's code.
    pub fn trust_code(&self, id: u64, endpoints: &[SocketAddr]) {
        if let Ok(mut ids) = self.friend_ids.lock() { ids.insert(id); }
        for endpoint in endpoints {
            if let Ok(mut set) = self.endpoints.lock() { set.insert(*endpoint); }
            if let Ok(mut ips) = self.friend_ips.lock() {
                if is_public_ip(endpoint.ip()) { ips.insert(endpoint.ip()); }
            }
        }
    }

    /// A friend who proved their id from a new port (their router changed it).
    pub fn trust_endpoint(&self, address: SocketAddr) {
        if let Ok(mut set) = self.endpoints.lock() { set.insert(address); }
    }

    /// A friend we already trust introduced another endpoint. Returns whether it is usable.
    pub fn accept_introduced(&self, address: SocketAddr) -> bool {
        let ip = address.ip();
        if address.port() == 0 || !(is_private_ip(ip) || is_public_ip(ip)) { return false; }
        if !(self.lan_trusted && is_private_ip(ip)) {
            if let Ok(mut set) = self.endpoints.lock() { set.insert(address); }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> SocketAddr { text.parse().unwrap() }

    #[test]
    fn private_networks_are_always_allowed_the_internet_is_not() {
        let policy = AddressPolicy::default();
        for ok in ["127.0.0.1:45888", "192.168.1.5:45888", "10.0.0.7:45888",
                   "172.16.4.4:45888", "172.31.255.1:45888", "100.100.1.1:45888"] {
            assert!(policy.allowed(addr(ok)), "{ok}");
        }
        for bad in ["8.8.8.8:45888", "172.15.0.1:45888", "172.32.0.1:45888", "100.63.0.1:45888", "1.2.3.4:45888"] {
            assert!(!policy.allowed(addr(bad)), "{bad}");
        }
        assert!(policy.allowed(addr("[::1]:45888")) && policy.allowed(addr("[fd12:3456::7]:45888")), "IPv6 loopback and unique-local addresses are private");
        assert!(!policy.allowed(addr("[2a00:1450::1]:45888")) && !policy.allowed(addr("[fe80::1]:45888")));
        assert!(!policy.allowed(addr("26.1.1.1:0")), "port 0 is never valid");
    }

    #[test]
    fn only_friends_from_an_imported_code_are_accepted_from_the_internet() {
        let policy = AddressPolicy::default();
        let friend = addr("203.0.113.7:51000");
        assert!(!policy.allowed(friend));
        policy.trust_code(42, &[friend, addr("192.168.0.10:45888")]);
        assert!(policy.allowed(friend) && policy.exact(friend));
        assert!(policy.id_expected(42) && !policy.id_expected(43));
        // The same friend with a different port (a router that changes ports) is allowed
        // through, but not "exact": the packet must prove its id.
        let moved = addr("203.0.113.7:61234");
        assert!(policy.allowed(moved) && !policy.exact(moved));
        // A stranger stays out.
        assert!(!policy.allowed(addr("198.51.100.9:51000")));
    }

    #[test]
    fn friends_can_introduce_other_friends_but_only_to_usable_addresses() {
        let policy = AddressPolicy::default();
        assert!(policy.accept_introduced(addr("203.0.113.55:40000")));
        assert!(policy.exact(addr("203.0.113.55:40000")));
        assert!(policy.accept_introduced(addr("192.168.1.9:45888")));
        for bad in ["0.0.0.0:45888", "255.255.255.255:45888", "224.0.0.1:45888", "169.254.1.1:45888", "203.0.113.5:0", "127.0.0.2:0"] {
            assert!(!policy.accept_introduced(addr(bad)), "{bad}");
        }
        assert!(policy.accept_introduced(addr("[2a00:1450:4001::5]:45888")), "global IPv6 addresses can be introduced");
        assert!(!policy.accept_introduced(addr("[fe80::1]:45888")) && !policy.accept_introduced(addr("[ff02::1]:45888")));
    }

    #[test]
    fn public_unicast_excludes_special_ranges() {
        assert!(is_public_unicast("93.184.216.34".parse().unwrap()));
        assert!(!is_public_unicast("192.168.0.1".parse().unwrap()));
        assert!(!is_public_unicast("0.1.2.3".parse().unwrap()));
    }

    #[test]
    fn an_ipv6_friend_from_a_code_is_trusted_like_an_ipv4_one() {
        let policy = AddressPolicy::default();
        let friend = addr("[2a00:1450:4001::5]:45888");
        assert!(!policy.allowed(friend));
        policy.trust_code(9, &[friend]);
        assert!(policy.allowed(friend) && policy.exact(friend) && policy.id_expected(9));
        assert!(policy.allowed(addr("[2a00:1450:4001::5]:50000")), "same address, other port: must still prove its id");
        assert!(!policy.allowed(addr("[2a00:1450:4001::6]:45888")));
    }

    #[test]
    fn address_classes_for_both_families() {
        let ip = |t: &str| t.parse::<IpAddr>().unwrap();
        assert!(is_public_ip(ip("2a00:1450::1")) && is_public_ip(ip("2001:4860:4860::8888")));
        assert!(!is_public_ip(ip("fe80::1")) && !is_public_ip(ip("fd00::1")) && !is_public_ip(ip("::1")) && !is_public_ip(ip("ff02::1")));
        assert!(is_private_ip(ip("fd00::1")) && is_private_ip(ip("fc12::9")) && is_private_ip(ip("::1")));
        assert!(!is_private_ip(ip("2a00::1")) && !is_private_ip(ip("fe80::1")));
        assert!(is_public_ip(ip("93.184.216.34")) && !is_public_ip(ip("192.168.0.1")));
    }
}
