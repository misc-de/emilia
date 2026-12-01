//! Address checks shared by the cast servers and the discovery: which
//! senders our UDP responders answer, and which hosts a URL that came in
//! over the network may point us at.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Whether `ip` is a LAN peer we answer on SSDP / mDNS: private, link-local,
/// loopback (IPv4 RFC 1918, 169.254/16; IPv6 ULA, fe80::/10) or on the
/// subnet of one of our interfaces. A spoofed public source would otherwise
/// turn the responders into a reflection amplifier.
pub(crate) fn is_lan_peer(ip: IpAddr) -> bool {
    match canonical(ip) {
        IpAddr::V4(v4) => {
            v4.is_private() || v4.is_link_local() || v4.is_loopback() || on_local_subnet(v4)
        }
        IpAddr::V6(v6) => v6.is_loopback() || is_ula(&v6) || is_v6_link_local(&v6),
    }
}

/// Whether `host` (a URL's host part) names this machine or a link-local
/// address: loopback, link-local, unspecified, `localhost`, or an IPv4
/// literal in a non-canonical spelling (`127.1`, `2130706433`, `0x7f.1`),
/// which resolvers still map to such addresses. A URL from a controller or
/// an SSDP reply must not make us fetch from our own local services.
pub(crate) fn is_forbidden_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host == "ip6-localhost"
        || host == "ip6-loopback"
        // Percent-encoded or zone-scoped hosts: no honest LAN URL needs them.
        || host.contains('%')
    {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match canonical(ip) {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_link_local() || v4.octets()[0] == 0,
            IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified() || is_v6_link_local(&v6),
        };
    }
    // A last label starting with a digit is no DNS name (no TLD does) but a
    // numeric address `getaddrinfo` would still accept in some odd form.
    host.rsplit('.')
        .next()
        .is_some_and(|l| l.starts_with(|c: char| c.is_ascii_digit()))
}

/// Host of an `http(s)://` URL (IPv6 without brackets), `None` when the
/// authority is missing or ambiguous (a backslash, which parsers split
/// differently).
pub(crate) fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let auth = rest.split(['/', '?', '#']).next()?;
    if auth.contains('\\') {
        return None;
    }
    let auth = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    let host = match auth.strip_prefix('[') {
        Some(v6) => v6.split_once(']')?.0,
        None => auth.split(':').next()?,
    };
    (!host.is_empty()).then_some(host)
}

/// Whether `url` is an `http(s)://` URL we may fetch from (its host is not
/// one [`is_forbidden_host`] refuses).
pub(crate) fn is_fetchable_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && url_host(url).is_some_and(|h| !is_forbidden_host(h))
}

/// An IPv4-mapped IPv6 address as the IPv4 address it is.
pub(crate) fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn is_ula(v6: &Ipv6Addr) -> bool {
    v6.segments()[0] & 0xfe00 == 0xfc00
}

fn is_v6_link_local(v6: &Ipv6Addr) -> bool {
    v6.segments()[0] & 0xffc0 == 0xfe80
}

/// Whether `ip` lies in the IPv4 subnet of one of our interfaces (a LAN
/// numbered with public addresses).
#[cfg(unix)]
fn on_local_subnet(ip: Ipv4Addr) -> bool {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list we only read and
    // free once with freeifaddrs.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return false;
    }
    let mut found = false;
    let mut cur = list;
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list getifaddrs returned; its
        // address pointers are null or point to sockaddrs of `sa_family`.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() {
            continue;
        }
        // SAFETY: see above; AF_INET entries carry sockaddr_in.
        let (addr, mask) = unsafe {
            if i32::from((*ifa.ifa_addr).sa_family) != libc::AF_INET {
                continue;
            }
            let a = &*(ifa.ifa_addr as *const libc::sockaddr_in);
            let m = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
            (
                u32::from_be(a.sin_addr.s_addr),
                u32::from_be(m.sin_addr.s_addr),
            )
        };
        if same_subnet(u32::from(ip), addr, mask) {
            found = true;
            break;
        }
    }
    // SAFETY: `list` came from a successful getifaddrs.
    unsafe { libc::freeifaddrs(list) };
    found
}

#[cfg(not(unix))]
fn on_local_subnet(_ip: Ipv4Addr) -> bool {
    false
}

/// `ip` and `addr` share the network part of `mask` (a /0 matches nothing:
/// that would be the whole internet).
fn same_subnet(ip: u32, addr: u32, mask: u32) -> bool {
    mask != 0 && ip & mask == addr & mask
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn lan_peers_are_private_or_link_local() {
        for ok in [
            "192.168.0.5",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "169.254.3.4",
            "127.0.0.1",
            "::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(is_lan_peer(ip(ok)), "{ok} should be a LAN peer");
        }
        for bad in ["8.8.8.8", "172.32.0.1", "2001:4860::8888", "::ffff:8.8.8.8"] {
            // Public sources are only answered on a public LAN subnet of
            // ours, which the test machine does not have for these.
            assert!(!is_lan_peer(ip(bad)), "{bad} should not be a LAN peer");
        }
    }

    #[test]
    fn subnet_match() {
        let a = u32::from(Ipv4Addr::new(203, 0, 113, 7));
        let peer = u32::from(Ipv4Addr::new(203, 0, 113, 200));
        let other = u32::from(Ipv4Addr::new(203, 0, 114, 1));
        let mask = u32::from(Ipv4Addr::new(255, 255, 255, 0));
        assert!(same_subnet(peer, a, mask));
        assert!(!same_subnet(other, a, mask));
        assert!(!same_subnet(other, a, 0));
    }

    #[test]
    fn local_hosts_are_forbidden() {
        for bad in [
            "localhost",
            "LOCALHOST.",
            "foo.localhost",
            "127.0.0.1",
            "127.8.9.10",
            "0.0.0.0",
            "169.254.169.254",
            "::1",
            "::",
            "fe80::1",
            "fe80::1%eth0",
            "::ffff:127.0.0.1",
            "127.1",
            "2130706433",
            "0x7f.0.0.1",
            "",
        ] {
            assert!(is_forbidden_host(bad), "{bad} should be forbidden");
        }
        for ok in [
            "192.168.0.10",
            "10.0.0.2",
            "fd00::2",
            "radio.example.com",
            "cafe.de",
            "my-nas.local",
        ] {
            assert!(!is_forbidden_host(ok), "{ok} should be allowed");
        }
    }

    #[test]
    fn url_hosts_and_fetchability() {
        assert_eq!(url_host("http://192.168.0.2:8080/a"), Some("192.168.0.2"));
        assert_eq!(url_host("http://[fe80::1]:80/x"), Some("fe80::1"));
        assert_eq!(url_host("https://u:p@host.lan/x"), Some("host.lan"));
        assert_eq!(url_host("http://host?x=1"), Some("host"));
        assert_eq!(url_host("http://127.0.0.1\\@evil.com/"), None);
        assert_eq!(url_host("http:///x"), None);
        assert!(is_fetchable_url("http://192.168.0.2:8080/a.mp3"));
        assert!(is_fetchable_url("HTTPS://radio.example/stream"));
        assert!(!is_fetchable_url("http://localhost:8770/mcp"));
        assert!(!is_fetchable_url("http://127.0.0.1:8770/"));
        assert!(!is_fetchable_url("http://[::1]/"));
        assert!(!is_fetchable_url("http://evil@127.0.0.1/"));
        assert!(!is_fetchable_url("http://169.254.169.254/latest"));
        assert!(!is_fetchable_url("file:///etc/passwd"));
    }
}
