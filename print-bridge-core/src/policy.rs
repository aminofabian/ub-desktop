//! Who may use the bridge and where it may send bytes (ADR 0075).
//!
//! * Sites: no `Origin` (local programs, the till's JVM, a typed URL), kiosk.ke and
//!   its subdomains over https, and loopback are allowed; any other site must be
//!   approved on this PC ([`crate::approvals`]).
//! * `Host` must be loopback, so a DNS-rebinding page cannot pose as the bridge.
//! * Network printers (`X-Printer-Host`) must resolve only to private or
//!   link-local addresses, on ports 9100–9109.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::ops::RangeInclusive;

/// Raw / JetDirect ports a receipt printer listens on.
pub const PRINTER_PORTS: RangeInclusive<u16> = 9100..=9109;

/// Longest origin the bridge will store or echo.
const MAX_ORIGIN_LEN: usize = 253 + "https://".len() + ":65535".len();

/// An origin split into its parts, lower-cased. Only `http`/`https` origins
/// with a plain host (and optional port) parse; paths, users and anything a
/// browser would never send as `Origin` are rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
}

impl Origin {
    pub fn parse(raw: &str) -> Option<Origin> {
        let raw = raw.trim();
        if raw.is_empty() || raw.len() > MAX_ORIGIN_LEN {
            return None;
        }
        let lower = raw.to_ascii_lowercase();
        let (scheme, rest) = lower.split_once("://")?;
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let (host, port) = match rest.rsplit_once(':') {
            // `[::1]:8080` and `host:8080`; a bare `[::1]` has no port part.
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) && !h.ends_with(':') => {
                (h, Some(p.parse::<u16>().ok().filter(|p| *p > 0)?))
            }
            _ => (rest, None),
        };
        if !valid_host(host) {
            return None;
        }
        Some(Origin {
            scheme: scheme.to_string(),
            host: host.to_string(),
            port,
        })
    }

    /// `scheme://host[:port]`, the form stored and compared.
    pub fn serialize(&self) -> String {
        match self.port {
            Some(p) => format!("{}://{}:{p}", self.scheme, self.host),
            None => format!("{}://{}", self.scheme, self.host),
        }
    }

    fn is_loopback(&self) -> bool {
        matches!(self.host.as_str(), "127.0.0.1" | "localhost" | "[::1]")
    }

    fn is_kiosk(&self) -> bool {
        self.scheme == "https"
            && self.port.is_none()
            && (self.host == "kiosk.ke" || self.host.ends_with(".kiosk.ke"))
    }
}

fn valid_host(host: &str) -> bool {
    if host == "[::1]" {
        return true;
    }
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.contains("..")
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// How the bridge treats a request's site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteDecision {
    /// No `Origin` header, kiosk.ke, loopback.
    Trusted,
    /// Approved on this PC.
    Approved,
    /// Anything else; carries the origin as the browser sent it (sanitised).
    NotApproved(String),
}

/// Classify a request by its `Origin` header. `is_approved` is asked only for
/// origins that could be approved (https, parseable).
pub fn classify_site(origin: Option<&str>, is_approved: impl Fn(&str) -> bool) -> SiteDecision {
    let Some(raw) = origin.map(str::trim) else {
        return SiteDecision::Trusted;
    };
    match Origin::parse(raw) {
        Some(o) if o.is_kiosk() || o.is_loopback() => SiteDecision::Trusted,
        Some(o) if o.scheme == "https" && is_approved(&o.serialize()) => SiteDecision::Approved,
        Some(o) => SiteDecision::NotApproved(o.serialize()),
        None => SiteDecision::NotApproved(sanitize_origin(raw)),
    }
}

/// An origin that may be approved: https, a real host, not already trusted.
pub fn approvable_origin(raw: &str) -> Option<String> {
    let o = Origin::parse(raw)?;
    (o.scheme == "https" && !o.is_kiosk() && !o.is_loopback()).then(|| o.serialize())
}

/// Safe to put in a header or JSON: printable ASCII, bounded.
pub fn sanitize_origin(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_graphic())
        .take(MAX_ORIGIN_LEN)
        .collect()
}

/// `Host` must name loopback. A missing `Host` (not a browser) is allowed.
pub fn host_header_ok(host: Option<&str>) -> bool {
    let Some(host) = host.map(|h| h.trim().to_ascii_lowercase()) else {
        return true;
    };
    let name = if let Some(rest) = host.strip_prefix("[::1]") {
        return rest.is_empty() || port_suffix_ok(rest);
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if port_suffix_ok(&format!(":{port}")) => name.to_string(),
            Some(_) => return false,
            None => host.clone(),
        }
    };
    name == "127.0.0.1" || name == "localhost"
}

fn port_suffix_ok(suffix: &str) -> bool {
    suffix
        .strip_prefix(':')
        .is_some_and(|p| !p.is_empty() && p.len() <= 5 && p.chars().all(|c| c.is_ascii_digit()))
}

/// Why a network printer target was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    Port,
    Resolve(String),
    Address,
}

/// Resolve `host:port` and return the address to connect to, if every address
/// it resolves to is on the local network and the port is a printer port.
/// The caller must connect to the returned address, not look the name up again.
pub fn check_printer_target(host: &str, port: u16) -> Result<SocketAddr, TargetError> {
    if !PRINTER_PORTS.contains(&port) {
        return Err(TargetError::Port);
    }
    let addrs: Vec<SocketAddr> = resolve(host, port)?;
    if addrs.is_empty() {
        return Err(TargetError::Resolve("printer host did not resolve".into()));
    }
    if !addrs.iter().all(|a| is_local_network(a.ip())) {
        return Err(TargetError::Address);
    }
    Ok(addrs[0])
}

/// Resolve without the policy; used when target checks are off.
pub fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, TargetError> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    (host, port)
        .to_socket_addrs()
        .map(|it| it.collect())
        .map_err(|e| TargetError::Resolve(e.to_string()))
}

/// Private or link-local, never loopback, public, multicast or unspecified.
pub fn is_local_network(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_local_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local_v4(v4),
            None => is_local_v6(v6),
        },
    }
}

fn is_local_v4(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

fn is_local_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    (first & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (first & 0xffc0) == 0xfe80 // fe80::/10 link local
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_parse_and_normalise() {
        let o = Origin::parse("HTTPS://Duka.Example.co.ke").unwrap();
        assert_eq!(o.serialize(), "https://duka.example.co.ke");
        assert_eq!(Origin::parse("https://a.ke:8443").unwrap().port, Some(8443));
        assert_eq!(Origin::parse("http://[::1]:3000").unwrap().host, "[::1]");
        for bad in [
            "",
            "null",
            "ftp://a.ke",
            "https://",
            "https://a.ke/path",
            "https://user@a.ke",
            "https://a.ke:0",
            "https://a.ke:99999",
            "https://a..ke",
            "https://a.ke\r\nX: y",
        ] {
            assert!(Origin::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn sites_are_classified() {
        let none = |_: &str| false;
        assert_eq!(classify_site(None, none), SiteDecision::Trusted);
        for trusted in [
            "https://kiosk.ke",
            "https://palmart.kiosk.ke",
            "http://127.0.0.1:5050",
            "http://localhost:3000",
            "http://[::1]:3000",
        ] {
            assert_eq!(classify_site(Some(trusted), none), SiteDecision::Trusted, "{trusted}");
        }
        for refused in [
            "http://palmart.kiosk.ke",
            "https://kiosk.ke.evil.com",
            "https://evilkiosk.ke",
            "https://kiosk.ke:8443",
        ] {
            assert!(
                matches!(classify_site(Some(refused), none), SiteDecision::NotApproved(_)),
                "{refused}"
            );
        }
        assert_eq!(
            classify_site(Some("null"), none),
            SiteDecision::NotApproved("null".into())
        );
    }

    #[test]
    fn approved_custom_domain_is_allowed_by_exact_origin() {
        let approved = |o: &str| o == "https://duka.example.co.ke";
        assert_eq!(
            classify_site(Some("https://DUKA.example.co.ke"), approved),
            SiteDecision::Approved
        );
        assert!(matches!(
            classify_site(Some("https://other.example.co.ke"), approved),
            SiteDecision::NotApproved(_)
        ));
        // http is never approved, even if the https form is.
        assert!(matches!(
            classify_site(Some("http://duka.example.co.ke"), approved),
            SiteDecision::NotApproved(_)
        ));
    }

    #[test]
    fn only_https_custom_sites_can_be_approved() {
        assert_eq!(
            approvable_origin(" https://Duka.example.co.ke ").as_deref(),
            Some("https://duka.example.co.ke")
        );
        assert!(approvable_origin("http://duka.example.co.ke").is_none());
        assert!(approvable_origin("https://palmart.kiosk.ke").is_none());
        assert!(approvable_origin("http://localhost:3000").is_none());
        assert!(approvable_origin("null").is_none());
    }

    #[test]
    fn sanitize_strips_control_and_space() {
        assert_eq!(sanitize_origin("a\r\nb c"), "abc");
    }

    #[test]
    fn host_header_must_be_loopback() {
        for ok in [None, Some("127.0.0.1:19500"), Some("localhost:19500"), Some("LOCALHOST"), Some("[::1]:19500")] {
            assert!(host_header_ok(ok), "{ok:?}");
        }
        for bad in [
            "evil.example:19500",
            "127.0.0.1.nip.io:19500",
            "192.168.1.5:19500",
            "localhost:abc",
            "[::2]:19500",
        ] {
            assert!(!host_header_ok(Some(bad)), "{bad}");
        }
    }

    #[test]
    fn printer_targets_must_be_lan_and_printer_ports() {
        assert_eq!(
            check_printer_target("192.168.1.50", 9100).unwrap(),
            "192.168.1.50:9100".parse().unwrap()
        );
        assert!(check_printer_target("10.0.0.2", 9109).is_ok());
        assert!(check_printer_target("172.16.4.4", 9100).is_ok());
        assert!(check_printer_target("169.254.3.4", 9100).is_ok());
        assert!(check_printer_target("fd00::12", 9100).is_ok());
        assert!(check_printer_target("[fe80::1]", 9100).is_ok());
        assert_eq!(check_printer_target("192.168.1.50", 9110), Err(TargetError::Port));
        assert_eq!(check_printer_target("192.168.1.50", 22), Err(TargetError::Port));
        for bad in ["127.0.0.1", "8.8.8.8", "172.32.0.1", "0.0.0.0", "::1", "2001:db8::1", "::ffff:8.8.8.8"] {
            assert_eq!(check_printer_target(bad, 9100), Err(TargetError::Address), "{bad}");
        }
        assert!(check_printer_target("::ffff:192.168.1.9", 9100).is_ok());
        assert!(check_printer_target("localhost", 9100).is_err());
    }
}
