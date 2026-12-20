//! SSRF guard: keep fetches away from localhost and private networks.
//!
//! Fetched pages and redirects are untrusted, so a URL that points at (or
//! resolves to) a loopback, private, link-local or otherwise non-public
//! address is refused unless the user opted in with `allow_private`.
//!
//! The guard is applied in three places:
//! * [`SsrfGuard::check_url`] before every request and redirect hop,
//! * [`GuardedResolver`] inside the HTTP client, so the address that is
//!   actually connected to is checked (covers DNS rebinding),
//! * the browser, which checks every document navigation the same way.

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use url::{Host, Url};

/// A request was refused by the SSRF guard.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("blocked by SSRF guard: {0}")]
pub struct SsrfBlocked(pub String);

/// True for addresses on the public internet.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let non_public = o[0] == 0 // "this network"
        || o[0] == 10 // private
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64/10 (also Tailscale)
        || o[0] == 127 // loopback
        || (o[0] == 169 && o[1] == 254) // link-local, cloud metadata
        || (o[0] == 172 && (o[1] & 0xf0) == 16) // private
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || (o[0] == 192 && o[1] == 0 && o[2] == 2) // TEST-NET-1
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 6to4 relay anycast
        || (o[0] == 192 && o[1] == 168) // private
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // TEST-NET-2
        || (o[0] == 203 && o[1] == 0 && o[2] == 113) // TEST-NET-3
        || o[0] >= 224; // multicast, reserved, broadcast
    !non_public
}

fn embedded_v4(hi: u16, lo: u16) -> Ipv4Addr {
    Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    // NAT64 well-known prefix 64:ff9b::/96 embeds an IPv4 address.
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        return is_public_v4(embedded_v4(s[6], s[7]));
    }
    // Everything else outside global unicast 2000::/3 is not public:
    // ::, ::1, IPv4-compatible, unique local fc00::/7, link-local fe80::/10,
    // site-local fec0::/10, multicast ff00::/8, discard 100::/64, ...
    if (s[0] & 0xe000) != 0x2000 {
        return false;
    }
    // 2001:0000::/23 IETF protocol assignments (Teredo, ORCHID, ...).
    if s[0] == 0x2001 && s[1] < 0x0200 {
        return false;
    }
    // Documentation ranges.
    if (s[0] == 0x2001 && s[1] == 0x0db8) || (s[0] == 0x3fff && (s[1] & 0xf000) == 0) {
        return false;
    }
    // 6to4 embeds an IPv4 address.
    if s[0] == 0x2002 {
        return is_public_v4(embedded_v4(s[1], s[2]));
    }
    true
}

/// Decides whether a URL may be fetched.
#[derive(Debug, Clone, Default)]
pub struct SsrfGuard {
    allow_private: bool,
    /// Exempt hosts, as `host` or `host:port` (lowercase).
    allow_hosts: HashSet<String>,
}

impl SsrfGuard {
    pub fn new(allow_private: bool) -> Self {
        Self {
            allow_private,
            allow_hosts: HashSet::new(),
        }
    }

    /// Exempt specific hosts (`host` or `host:port`) from the guard, for
    /// example a local dev server, without opening up everything.
    pub fn with_allowed_hosts<I, S>(mut self, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.allow_hosts = hosts
            .into_iter()
            .map(|h| h.as_ref().trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        self
    }

    pub fn allows_private(&self) -> bool {
        self.allow_private
    }

    /// Is this URL's host on the exemption list?
    pub fn host_is_exempt(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if self.allow_hosts.contains(&host) {
            return true;
        }
        url.port_or_known_default()
            .is_some_and(|port| self.allow_hosts.contains(&format!("{host}:{port}")))
    }

    /// Is this bare hostname exempt on any port? Used by the resolver,
    /// which is not told the port.
    fn name_is_exempt(&self, name: &str) -> bool {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        self.allow_hosts.iter().any(|entry| {
            entry == &name
                || entry
                    .rsplit_once(':')
                    .is_some_and(|(h, p)| h == name && p.parse::<u16>().is_ok())
        })
    }

    pub fn check_ip(&self, ip: IpAddr) -> Result<(), SsrfBlocked> {
        if self.allow_private || is_public_ip(ip) {
            Ok(())
        } else {
            Err(SsrfBlocked(format!(
                "{ip} is a private or local address (use --allow-private to permit)"
            )))
        }
    }

    /// Scheme and literal-host checks that need no DNS lookup.
    pub fn check_url_sync(&self, url: &Url) -> Result<(), SsrfBlocked> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(SsrfBlocked(format!(
                "unsupported URL scheme `{}` (only http and https)",
                url.scheme()
            )));
        }
        if self.host_is_exempt(url) {
            return Ok(());
        }
        match url.host() {
            None => Err(SsrfBlocked("URL has no host".into())),
            Some(Host::Ipv4(ip)) => self.check_ip(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => self.check_ip(IpAddr::V6(ip)),
            Some(Host::Domain(name)) => {
                if self.allow_private {
                    return Ok(());
                }
                let n = name.trim_end_matches('.').to_ascii_lowercase();
                if n == "localhost" || n.ends_with(".localhost") {
                    return Err(SsrfBlocked(format!(
                        "{name} is a local address (use --allow-private to permit)"
                    )));
                }
                Ok(())
            }
        }
    }

    /// Full check: scheme, literal host, and every address the host
    /// resolves to. A host that does not resolve passes; the HTTP client
    /// will report the DNS failure itself.
    pub async fn check_url(&self, url: &Url) -> Result<(), SsrfBlocked> {
        self.check_url_sync(url)?;
        if self.allow_private || self.host_is_exempt(url) {
            return Ok(());
        }
        if let Some(Host::Domain(name)) = url.host() {
            let port = url.port_or_known_default().unwrap_or(80);
            if let Ok(addrs) = tokio::net::lookup_host((name, port)).await {
                for addr in addrs {
                    if !is_public_ip(addr.ip()) {
                        return Err(SsrfBlocked(format!(
                            "{name} resolves to {}, a private or local address \
                             (use --allow-private to permit)",
                            addr.ip()
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// DNS resolver for the HTTP client that refuses non-public addresses.
///
/// `exempt_host` is the configured proxy host, which the user chose and
/// which is allowed to be local.
pub struct GuardedResolver {
    guard: Arc<SsrfGuard>,
    exempt_host: Option<String>,
}

impl GuardedResolver {
    pub fn new(guard: Arc<SsrfGuard>, exempt_host: Option<String>) -> Self {
        Self {
            guard,
            exempt_host: exempt_host.map(|h| h.to_ascii_lowercase()),
        }
    }
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let guard = self.guard.clone();
        let host = name.as_str().to_string();
        let exempt = guard.name_is_exempt(&host)
            || self
                .exempt_host
                .as_deref()
                .is_some_and(|h| h == host.to_ascii_lowercase());
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if !exempt && !guard.allows_private() {
                for addr in &addrs {
                    if !is_public_ip(addr.ip()) {
                        let blocked = SsrfBlocked(format!(
                            "{host} resolves to {}, a private or local address \
                             (use --allow-private to permit)",
                            addr.ip()
                        ));
                        return Err(Box::new(blocked) as Box<dyn std::error::Error + Send + Sync>);
                    }
                }
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Find an [`SsrfBlocked`] anywhere in an error's source chain.
pub fn find_ssrf_block<'a>(err: &'a (dyn std::error::Error + 'static)) -> Option<&'a SsrfBlocked> {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = current {
        if let Some(b) = e.downcast_ref::<SsrfBlocked>() {
            return Some(b);
        }
        current = e.source();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse().unwrap())
    }
    fn v6(s: &str) -> IpAddr {
        IpAddr::V6(s.parse().unwrap())
    }

    #[test]
    fn private_and_special_ipv4_ranges_are_not_public() {
        for ip in [
            "0.0.0.0",
            "10.0.0.1",
            "10.255.255.255",
            "100.64.0.1",
            "100.100.100.100",
            "100.127.255.255",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.7",
            "203.0.113.9",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(!is_public_ip(v4(ip)), "{ip} should not be public");
        }
    }

    #[test]
    fn ordinary_ipv4_addresses_are_public() {
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.167.255.255",
            "192.169.0.1",
            "198.17.255.255",
            "198.20.0.1",
            "223.255.255.255",
        ] {
            assert!(is_public_ip(v4(ip)), "{ip} should be public");
        }
    }

    #[test]
    fn special_ipv6_ranges_are_not_public() {
        for ip in [
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.1",
            "::127.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b::a00:1",
            "64:ff9b:1::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "2001::1",
            "2002:7f00:1::1",
            "2002:c0a8:101::1",
            "100::1",
            "3fff::1",
        ] {
            assert!(!is_public_ip(v6(ip)), "{ip} should not be public");
        }
    }

    #[test]
    fn ordinary_ipv6_addresses_are_public() {
        for ip in [
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "2a00:1450:4001:81b::200e",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert!(is_public_ip(v6(ip)), "{ip} should be public");
        }
    }

    #[test]
    fn literal_hosts_are_checked_without_dns() {
        let g = SsrfGuard::new(false);
        for url in [
            "http://127.0.0.1/",
            "http://127.0.0.1:8080/admin",
            "http://[::1]/",
            "http://10.1.2.3/",
            "http://192.168.0.1/router",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.101.102.103/",
            "http://localhost/",
            "http://LOCALHOST:3000/",
            "http://foo.localhost/",
            "http://localhost./",
            // alternate spellings of 127.0.0.1 that the URL parser normalizes
            "http://2130706433/",
            "http://0x7f000001/",
            "http://0177.0.0.1/",
            "http://127.1/",
            "http://[::ffff:127.0.0.1]/",
            "http://0.0.0.0/",
        ] {
            let u = Url::parse(url).unwrap();
            assert!(g.check_url_sync(&u).is_err(), "{url} should be blocked");
        }
        for url in ["http://93.184.216.34/", "https://example.com/"] {
            let u = Url::parse(url).unwrap();
            assert!(g.check_url_sync(&u).is_ok(), "{url} should be allowed");
        }
    }

    #[test]
    fn only_http_and_https_are_allowed_even_with_allow_private() {
        for allow in [false, true] {
            let g = SsrfGuard::new(allow);
            for url in [
                "file:///etc/passwd",
                "ftp://example.com/",
                "data:text/html,hi",
                "javascript:alert(1)",
                "chrome://settings",
            ] {
                let u = Url::parse(url).unwrap();
                assert!(g.check_url_sync(&u).is_err(), "{url} should be blocked");
            }
        }
    }

    #[test]
    fn allow_private_permits_local_addresses() {
        let g = SsrfGuard::new(true);
        for url in [
            "http://127.0.0.1:8080/",
            "http://localhost/",
            "http://10.0.0.1/",
        ] {
            let u = Url::parse(url).unwrap();
            assert!(g.check_url_sync(&u).is_ok(), "{url}");
        }
    }

    #[test]
    fn exempt_hosts_pass_and_everything_else_stays_guarded() {
        let g =
            SsrfGuard::new(false).with_allowed_hosts(["127.0.0.1:8080", "NAS.local", "[::1]:9000"]);
        for url in [
            "http://127.0.0.1:8080/x",
            "http://nas.local/share",
            "http://nas.local:5000/share",
            "http://[::1]:9000/",
        ] {
            assert!(g.check_url_sync(&Url::parse(url).unwrap()).is_ok(), "{url}");
        }
        for url in [
            "http://127.0.0.1:8081/x",
            "http://127.0.0.1/x",
            "http://localhost:8080/x",
            "http://[::1]:9001/",
            "http://10.0.0.1/",
        ] {
            assert!(
                g.check_url_sync(&Url::parse(url).unwrap()).is_err(),
                "{url}"
            );
        }
        assert!(g.name_is_exempt("nas.local"));
        assert!(!g.name_is_exempt("other.local"));
    }

    #[tokio::test]
    async fn hostnames_that_resolve_to_loopback_are_blocked() {
        let g = SsrfGuard::new(false);
        let u = Url::parse("http://localhost:9/").unwrap();
        let err = g.check_url(&u).await.unwrap_err();
        assert!(err.to_string().contains("SSRF"), "{err}");
    }

    #[tokio::test]
    async fn the_resolver_refuses_loopback_and_honours_the_exemption() {
        let name = || "localhost".parse::<Name>().unwrap();
        let strict = GuardedResolver::new(Arc::new(SsrfGuard::new(false)), None);
        let err = match strict.resolve(name()).await {
            Ok(_) => panic!("localhost must not resolve through the guard"),
            Err(e) => e,
        };
        assert!(find_ssrf_block(err.as_ref()).is_some(), "{err}");

        let exempt =
            GuardedResolver::new(Arc::new(SsrfGuard::new(false)), Some("LocalHost".into()));
        assert!(exempt.resolve(name()).await.is_ok());

        let open = GuardedResolver::new(Arc::new(SsrfGuard::new(true)), None);
        assert!(open.resolve(name()).await.is_ok());
    }
}
