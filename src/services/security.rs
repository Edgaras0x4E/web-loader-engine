use crate::config::Config;
use crate::error::{AppError, Result};
use dashmap::DashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use url::{Host, Url};

const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const REFUSAL_MEMORY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNetwork {
    addr: IpAddr,
    prefix: u8,
}

impl IpNetwork {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (addr_text, prefix_text) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (text, None),
        };

        let addr: IpAddr = addr_text.trim().parse().ok()?;
        let max_prefix: u8 = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix_text {
            Some(prefix) => prefix
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|prefix| *prefix <= max_prefix)?,
            None => max_prefix,
        };

        Some(Self { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - u32::from(self.prefix))
                };
                (u32::from(net) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - u32::from(self.prefix))
                };
                (u128::from(net) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    }
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();

    let non_public = o[0] == 0                              // 0.0.0.0/8, includes the unspecified address
        || o[0] == 10                                       // 10.0.0.0/8 private
        || (o[0] == 100 && (o[1] & 0xc0) == 64)             // 100.64.0.0/10 shared address space
        || o[0] == 127                                      // 127.0.0.0/8 loopback
        || (o[0] == 169 && o[1] == 254)                     // 169.254.0.0/16 link-local, cloud metadata
        || (o[0] == 172 && (o[1] & 0xf0) == 16)             // 172.16.0.0/12 private
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)          // 192.0.0.0/24 protocol assignments
        || (o[0] == 192 && o[1] == 0 && o[2] == 2)          // 192.0.2.0/24 documentation
        || (o[0] == 192 && o[1] == 168)                     // 192.168.0.0/16 private
        || (o[0] == 198 && (o[1] & 0xfe) == 18)             // 198.18.0.0/15 benchmarking
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)       // 198.51.100.0/24 documentation
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)        // 203.0.113.0/24 documentation
        || o[0] >= 224; // 224.0.0.0/4 multicast, 240.0.0.0/4 reserved, broadcast

    !non_public
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();

    // ::/96 and ::ffff:0:0/96: unspecified, loopback, IPv4-compatible and IPv4-mapped.
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && (s[5] == 0 || s[5] == 0xffff)
    {
        return false;
    }

    // NAT64 (64:ff9b::/96) and 6to4 (2002::/16) carry an IPv4 address. That address decides.
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        return is_public_ipv4(embedded_ipv4(s[6], s[7]));
    }
    if s[0] == 0x2002 {
        return is_public_ipv4(embedded_ipv4(s[1], s[2]));
    }

    let non_public = (s[0] & 0xfe00) == 0xfc00              // fc00::/7 unique local
        || (s[0] & 0xffc0) == 0xfe80                        // fe80::/10 link-local
        || (s[0] & 0xffc0) == 0xfec0                        // fec0::/10 site-local (deprecated)
        || (s[0] & 0xff00) == 0xff00                        // ff00::/8 multicast
        || (s[0] == 0x2001 && s[1] == 0x0db8); // 2001:db8::/32 documentation

    !non_public
}

fn embedded_ipv4(high: u16, low: u16) -> Ipv4Addr {
    Ipv4Addr::new((high >> 8) as u8, high as u8, (low >> 8) as u8, low as u8)
}

// `localhost.` and `LOCALHOST` name the same host as `localhost`.
fn normalize_hostname(host: &str) -> String {
    host.trim_end_matches('.').to_lowercase()
}

fn refusal_key(host: &str) -> String {
    normalize_hostname(host.trim_start_matches('[').trim_end_matches(']'))
}

async fn resolve_host(host: &str, port: u16) -> Result<Vec<IpAddr>> {
    match tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host, port))).await {
        Ok(Ok(addrs)) => Ok(addrs.map(|addr| addr.ip()).collect()),
        Ok(Err(e)) => Err(AppError::InvalidUrl(format!(
            "Could not resolve host {}: {}",
            host, e
        ))),
        Err(_) => Err(AppError::InvalidUrl(format!(
            "Timed out resolving host {}",
            host
        ))),
    }
}

struct CircuitBreakerState {
    failures: usize,
    last_failure: Instant,
    open_until: Option<Instant>,
}

struct RateLimitState {
    requests: usize,
    window_start: Instant,
}

pub struct SecurityService {
    config: Config,
    circuit_breakers: DashMap<String, CircuitBreakerState>,
    rate_limits: DashMap<String, RateLimitState>,
    allowed_networks: Vec<IpNetwork>,
    /// Hosts that the egress proxy refused a short time ago, with the reason.
    refusals: DashMap<String, (Instant, String)>,
}

impl SecurityService {
    pub fn new(config: Config) -> Self {
        let mut allowed_networks = Vec::new();
        for entry in &config.allow_private_networks {
            match IpNetwork::parse(entry) {
                Some(network) => allowed_networks.push(network),
                None => warn!("Ignoring invalid ALLOW_PRIVATE_NETWORKS entry: {}", entry),
            }
        }
        if !allowed_networks.is_empty() {
            info!(
                "Non-public networks allowed by ALLOW_PRIVATE_NETWORKS: {}",
                config.allow_private_networks.join(", ")
            );
        }

        Self {
            config,
            circuit_breakers: DashMap::new(),
            rate_limits: DashMap::new(),
            allowed_networks,
            refusals: DashMap::new(),
        }
    }

    /// Checks the text of the URL only. `check_url` also resolves the host.
    pub fn validate_url(&self, url_str: &str) -> Result<Url> {
        let url = Url::parse(url_str)
            .map_err(|e| AppError::InvalidUrl(format!("Invalid URL format: {}", e)))?;

        if !["http", "https"].contains(&url.scheme()) {
            return Err(AppError::InvalidUrl(format!(
                "Invalid scheme: {}. Only http and https are allowed",
                url.scheme()
            )));
        }

        self.check_host(&url)?;

        Ok(url)
    }

    pub async fn check_url(&self, url_str: &str) -> Result<Url> {
        let url = self.validate_url(url_str)?;
        self.check_resolution(&url).await?;
        Ok(url)
    }

    pub async fn check_request_url(&self, url_str: &str) -> Result<()> {
        let url = Url::parse(url_str)
            .map_err(|e| AppError::InvalidUrl(format!("Invalid URL format: {}", e)))?;

        match url.scheme() {
            "http" | "https" | "ws" | "wss" => {}
            // These schemes do not open a network connection.
            "data" | "blob" | "about" | "chrome-error" => return Ok(()),
            other => {
                return Err(AppError::BlockedUrl(format!(
                    "Scheme {} is not allowed",
                    other
                )));
            }
        }

        self.check_host(&url)?;
        self.check_resolution(&url).await
    }

    /// Returns the checked addresses of a host. A caller that connects to one of
    /// them, and not to the name, cannot be sent to a different address.
    pub async fn resolve_allowed(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = host.parse::<IpAddr>() {
            self.check_ip(ip)?;
            return Ok(vec![SocketAddr::new(ip, port)]);
        }

        self.check_name(host)?;
        let addrs = resolve_host(host, port).await?;
        self.check_resolved(host, &addrs)?;
        Ok(addrs.into_iter().map(|ip| SocketAddr::new(ip, port)).collect())
    }

    pub fn note_refusal(&self, host: &str, reason: String) {
        self.refusals
            .retain(|_, (at, _)| at.elapsed() < REFUSAL_MEMORY);
        self.refusals
            .insert(refusal_key(host), (Instant::now(), reason));
    }

    pub fn recent_refusal(&self, hosts: &[String]) -> Option<String> {
        hosts.iter().find_map(|host| {
            self.refusals
                .get(&refusal_key(host))
                .filter(|entry| entry.0.elapsed() < REFUSAL_MEMORY)
                .map(|entry| entry.1.clone())
        })
    }

    pub fn check_resolved(&self, host: &str, addrs: &[IpAddr]) -> Result<()> {
        if addrs.is_empty() {
            return Err(AppError::InvalidUrl(format!(
                "Host {} did not resolve to an address",
                host
            )));
        }

        for ip in addrs {
            if !self.is_ip_allowed(*ip) {
                return Err(AppError::BlockedUrl(format!(
                    "Access to {} is not allowed: it resolves to the non-public address {}",
                    host, ip
                )));
            }
        }

        Ok(())
    }

    fn is_ip_allowed(&self, ip: IpAddr) -> bool {
        is_public_ip(ip) || self.allowed_networks.iter().any(|network| network.contains(ip))
    }

    fn check_ip(&self, ip: IpAddr) -> Result<()> {
        if self.is_ip_allowed(ip) {
            Ok(())
        } else {
            Err(AppError::BlockedUrl(format!(
                "Access to {} is not allowed: not a public address",
                ip
            )))
        }
    }

    /// With an allowed network, the resolved address decides, so that an allowed
    /// internal host can be addressed by a name such as a Docker service name.
    fn name_rules_apply(&self) -> bool {
        self.allowed_networks.is_empty()
    }

    fn check_host(&self, url: &Url) -> Result<()> {
        match url.host() {
            None => Err(AppError::InvalidUrl("URL must have a host".to_string())),
            Some(Host::Ipv4(ip)) => self.check_ip(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => self.check_ip(IpAddr::V6(ip)),
            Some(Host::Domain(domain)) => self.check_name(domain),
        }
    }

    fn check_name(&self, domain: &str) -> Result<()> {
        let name = normalize_hostname(domain);
        if name.is_empty() {
            return Err(AppError::InvalidUrl("URL must have a host".to_string()));
        }

        if let Ok(ip) = name.parse::<IpAddr>() {
            return self.check_ip(ip);
        }

        if self.name_rules_apply() {
            if name == "localhost" || name.ends_with(".localhost") {
                return Err(AppError::BlockedUrl(format!(
                    "Access to {} is not allowed",
                    domain
                )));
            }
            if !name.contains('.') {
                return Err(AppError::InvalidUrl(
                    "URL must have a valid TLD".to_string(),
                ));
            }
        }

        Ok(())
    }

    async fn check_resolution(&self, url: &Url) -> Result<()> {
        let Some(Host::Domain(domain)) = url.host() else {
            return Ok(());
        };

        let port = url.port_or_known_default().unwrap_or(80);
        let addrs = resolve_host(domain, port).await?;
        self.check_resolved(domain, &addrs)
    }

    pub fn check_circuit_breaker(&self, domain: &str) -> Result<()> {
        if let Some(state) = self.circuit_breakers.get(domain) {
            if let Some(open_until) = state.open_until {
                if Instant::now() < open_until {
                    warn!("Circuit breaker open for domain: {}", domain);
                    return Err(AppError::CircuitBreakerOpen(domain.to_string()));
                }
            }
        }
        Ok(())
    }

    pub fn record_failure(&self, domain: &str) {
        let mut entry = self.circuit_breakers.entry(domain.to_string())
            .or_insert(CircuitBreakerState {
                failures: 0,
                last_failure: Instant::now(),
                open_until: None,
            });

        entry.failures += 1;
        entry.last_failure = Instant::now();

        if entry.failures >= 5 {
            entry.open_until = Some(Instant::now() + Duration::from_secs(60));
            warn!("Circuit breaker opened for domain: {} (failures: {})", domain, entry.failures);
        }
    }

    pub fn record_success(&self, domain: &str) {
        if let Some(mut entry) = self.circuit_breakers.get_mut(domain) {
            entry.failures = 0;
            entry.open_until = None;
        }
    }

    pub fn check_rate_limit(&self, domain: &str) -> Result<()> {
        let now = Instant::now();
        let window = Duration::from_secs(60);
        let max_requests = self.config.max_requests_per_page;

        let mut entry = self.rate_limits.entry(domain.to_string())
            .or_insert(RateLimitState {
                requests: 0,
                window_start: now,
            });

        if now.duration_since(entry.window_start) > window {
            entry.requests = 0;
            entry.window_start = now;
        }

        entry.requests += 1;

        if entry.requests > max_requests {
            warn!("Rate limit exceeded for domain: {}", domain);
            return Err(AppError::RateLimitExceeded(domain.to_string()));
        }

        Ok(())
    }

    pub fn check_domain_count(&self, domains: &[String]) -> Result<()> {
        if domains.len() > self.config.max_domains_per_page {
            return Err(AppError::TooManyDomains(domains.len()));
        }
        Ok(())
    }

    pub fn extract_domain(url: &Url) -> String {
        url.host_str().unwrap_or("unknown").to_string()
    }
}

impl Default for SecurityService {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> SecurityService {
        SecurityService::new(Config::default())
    }

    fn service_allowing(networks: &[&str]) -> SecurityService {
        SecurityService::new(Config {
            allow_private_networks: networks.iter().map(|n| n.to_string()).collect(),
            ..Config::default()
        })
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn is_blocked<T>(result: &Result<T>) -> bool {
        matches!(result, Err(AppError::BlockedUrl(_)))
    }

    fn is_invalid<T>(result: &Result<T>) -> bool {
        matches!(result, Err(AppError::InvalidUrl(_)))
    }

    #[test]
    fn public_addresses_are_public() {
        for addr in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "172.15.255.255",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert!(is_public_ip(ip(addr)), "{}", addr);
        }
    }

    #[test]
    fn non_public_addresses_are_not_public() {
        for addr in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:8.8.8.8",
            "::7f00:1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "64:ff9b::a00:1",
            "64:ff9b::7f00:1",
            "2002:a00:1::1",
            "2002:7f00:1::1",
        ] {
            assert!(!is_public_ip(ip(addr)), "{}", addr);
        }
    }

    #[test]
    fn network_parses_and_matches() {
        let network = IpNetwork::parse("10.20.0.0/16").unwrap();
        assert!(network.contains(ip("10.20.255.1")));
        assert!(!network.contains(ip("10.21.0.1")));
        assert!(!network.contains(ip("fd00::1")));

        let single = IpNetwork::parse("192.168.1.10").unwrap();
        assert!(single.contains(ip("192.168.1.10")));
        assert!(!single.contains(ip("192.168.1.11")));

        let v6 = IpNetwork::parse("fd00:1234::/32").unwrap();
        assert!(v6.contains(ip("fd00:1234:5678::1")));
        assert!(!v6.contains(ip("fd00:1235::1")));

        assert!(IpNetwork::parse("0.0.0.0/0").unwrap().contains(ip("8.8.8.8")));
        assert!(IpNetwork::parse("10.0.0.0/33").is_none());
        assert!(IpNetwork::parse("not-a-network").is_none());
        assert!(IpNetwork::parse("").is_none());
    }

    #[test]
    fn validate_url_accepts_public_urls() {
        let service = service();
        for url in [
            "https://example.com/",
            "http://example.com:8080/path?q=1",
            "https://sub.example.co.uk/a",
            "https://8.8.8.8/",
            "https://[2606:4700:4700::1111]/",
        ] {
            assert!(service.validate_url(url).is_ok(), "{}", url);
        }
    }

    #[test]
    fn validate_url_refuses_non_public_literals() {
        let service = service();
        for url in [
            "http://127.0.0.1/",
            "http://127.0.0.1:14786/health",
            "http://127.0.0.1./",
            "http://0.0.0.0/",
            "http://10.0.0.5/",
            "http://172.17.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "http://2130706433/",
            "http://0x7f.0.0.1/",
            "http://0177.0.0.1/",
            "http://127.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:7f00:1]/",
            "http://[fd00::1]/",
            "http://[fe80::1]/",
        ] {
            assert!(is_blocked(&service.validate_url(url)), "{}", url);
        }
    }

    #[test]
    fn validate_url_refuses_localhost_names() {
        let service = service();
        for url in [
            "http://localhost/",
            "http://localhost:14786/health",
            "http://localhost./",
            "http://localhost.:14786/health",
            "http://LOCALHOST/",
            "http://LocalHost.:8080/",
            "http://app.localhost/",
            "http://app.localhost./",
        ] {
            assert!(is_blocked(&service.validate_url(url)), "{}", url);
        }
    }

    #[test]
    fn validate_url_refuses_names_without_dot_and_other_schemes() {
        let service = service();
        for url in [
            "http://redis/",
            "http://tika:9998/",
            "http://redis./",
            "file:///etc/passwd",
            "file:///etc/hostname",
            "ftp://example.com/",
            "chrome://version/",
            "javascript:alert(1)",
            "data:text/html,hi",
            "not a url",
        ] {
            assert!(is_invalid(&service.validate_url(url)), "{}", url);
        }
    }

    #[test]
    fn resolved_addresses_must_all_be_public() {
        let service = service();

        assert!(service
            .check_resolved("example.com", &[ip("93.184.216.34"), ip("2606:2800:220:1::1")])
            .is_ok());
        assert!(is_blocked(
            &service.check_resolved("loopback.example.com", &[ip("127.0.0.1")])
        ));
        assert!(is_blocked(
            &service.check_resolved("metadata.example.com", &[ip("169.254.169.254")])
        ));
        assert!(is_blocked(
            &service.check_resolved("v6.example.com", &[ip("fd00::1")])
        ));
        assert!(is_blocked(&service.check_resolved(
            "mixed.example.com",
            &[ip("93.184.216.34"), ip("10.0.0.5")]
        )));
        assert!(is_invalid(&service.check_resolved("empty.example.com", &[])));
    }

    #[test]
    fn allowed_networks_permit_listed_addresses_only() {
        let service = service_allowing(&["10.20.0.0/16", "127.0.0.1"]);

        assert!(service.validate_url("http://10.20.3.4/").is_ok());
        assert!(service.validate_url("http://127.0.0.1:8080/").is_ok());
        assert!(is_blocked(&service.validate_url("http://10.21.0.1/")));
        assert!(is_blocked(&service.validate_url("http://127.0.0.2/")));

        assert!(service.validate_url("http://wiki:8080/").is_ok());
        assert!(service.check_resolved("wiki", &[ip("10.20.0.7")]).is_ok());
        assert!(is_blocked(
            &service.check_resolved("wiki", &[ip("10.20.0.7"), ip("192.168.1.1")])
        ));
    }

    #[tokio::test]
    async fn host_that_resolves_to_a_private_address_is_refused() {
        let service = service();
        let url = Url::parse("http://localhost/").unwrap();

        assert!(is_blocked(&service.check_resolution(&url).await));
    }

    #[tokio::test]
    async fn resolve_allowed_returns_checked_addresses_only() {
        let service = service();

        assert_eq!(
            service.resolve_allowed("8.8.8.8", 443).await.unwrap(),
            vec!["8.8.8.8:443".parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(
            service.resolve_allowed("[2606:4700:4700::1111]", 443).await.unwrap(),
            vec!["[2606:4700:4700::1111]:443".parse::<SocketAddr>().unwrap()]
        );
        assert!(is_blocked(&service.resolve_allowed("127.0.0.1", 80).await));
        assert!(is_blocked(&service.resolve_allowed("[::1]", 80).await));
        assert!(is_blocked(&service.resolve_allowed("169.254.169.254", 80).await));
        assert!(is_blocked(&service.resolve_allowed("localhost.", 80).await));
        assert!(is_invalid(&service.resolve_allowed("redis", 6379).await));

        let allowing = service_allowing(&["127.0.0.2/32"]);
        assert!(is_blocked(&allowing.resolve_allowed("localhost", 80).await));
        assert!(allowing.resolve_allowed("127.0.0.2", 80).await.is_ok());
    }

    #[test]
    fn a_refusal_is_remembered_for_its_host() {
        let service = service();
        service.note_refusal("[::1]", "refused".to_string());
        service.note_refusal("Internal.Example.com.", "refused too".to_string());

        assert_eq!(
            service.recent_refusal(&["::1".to_string()]),
            Some("refused".to_string())
        );
        assert_eq!(
            service.recent_refusal(&["other.example.com".to_string(), "internal.example.com".to_string()]),
            Some("refused too".to_string())
        );
        assert_eq!(service.recent_refusal(&["example.com".to_string()]), None);
    }

    #[tokio::test]
    async fn unresolvable_host_is_refused() {
        let service = service();

        assert!(is_invalid(
            &service
                .check_url("http://name-that-does-not-resolve.invalid/")
                .await
        ));
    }

    #[tokio::test]
    async fn check_url_refuses_literals_without_resolving() {
        let service = service();

        assert!(is_blocked(
            &service.check_url("http://169.254.169.254/latest/meta-data/").await
        ));
        assert!(is_blocked(
            &service.check_url("http://localhost.:14786/health").await
        ));
        assert!(service.check_url("https://8.8.8.8/").await.is_ok());
    }

    #[tokio::test]
    async fn request_urls_are_checked_by_scheme_and_address() {
        let service = service();

        for url in [
            "data:text/plain,hello",
            "blob:https://example.com/0d0c1b7e",
            "about:blank",
            "about:srcdoc",
            "https://8.8.8.8/x.js",
        ] {
            assert!(service.check_request_url(url).await.is_ok(), "{}", url);
        }

        for url in [
            "file:///etc/passwd",
            "chrome://version/",
            "ftp://example.com/x",
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.2:8080/secret",
            "http://localhost.:14786/health",
            "ws://127.0.0.1:9222/devtools",
            "http://[::1]:9222/json",
        ] {
            assert!(service.check_request_url(url).await.is_err(), "{}", url);
        }
    }
}
