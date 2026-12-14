//! Host rules of `net.allow`: `host:port`.
//!
//! - `api.anthropic.com:443` is that host on that port.
//! - `*.crates.io:443` is every name below `crates.io`, not `crates.io`
//!   itself.
//! - `host:*` is every port of the host.
//! - An IP address matches only when a client asks for it as an address;
//!   `[::1]:443` writes an IPv6 address.
//!
//! Names are compared without case and without a trailing dot. The proxy
//! resolves names outside the box; nothing inside it resolves any.

use std::fmt;
use std::str::FromStr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRule {
    /// Lower case; `*.` in front for a suffix rule.
    pub host: String,
    /// `None` is every port.
    pub port: Option<u16>,
}

impl FromStr for HostRule {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("net.allow: {s} is not host:port (e.g. api.anthropic.com:443)");
        let (host, port) = split_host_port(s.trim()).ok_or_else(bad)?;
        let host = normalize_host(host);
        let name = host.strip_prefix("*.").unwrap_or(&host);
        if name.is_empty()
            || name.contains('*')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-.:_".contains(&b))
        {
            return Err(bad());
        }
        let port = match port {
            "*" => None,
            p => Some(p.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(bad)?),
        };
        Ok(HostRule { host, port })
    }
}

impl fmt::Display for HostRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match self.port {
            Some(p) => write!(f, "{host}:{p}"),
            None => write!(f, "{host}:*"),
        }
    }
}

impl HostRule {
    pub fn matches(&self, host: &str, port: u16) -> bool {
        if self.port.is_some_and(|p| p != port) {
            return false;
        }
        let host = normalize_host(host);
        match self.host.strip_prefix("*.") {
            // A wildcard suffix rule applies to domain names, never to IP literals.
            Some(_) if host.parse::<std::net::IpAddr>().is_ok() => false,
            Some(suffix) => host.len() > suffix.len() + 1 && host.ends_with(&format!(".{suffix}")),
            None => host == self.host,
        }
    }
}

/// Whether `host` holds only characters that a valid hostname or IP literal can
/// contain (rejecting control bytes, whitespace, quotes, and escape sequences
/// before they reach answers, ledgers, or stderr).
pub fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.:_".contains(&b))
}

/// Whether any rule lets `host:port` through.
pub fn allowed(rules: &[HostRule], host: &str, port: u16) -> bool {
    rules.iter().any(|r| r.matches(host, port))
}

/// `host:port`, `[v6]:port`.
pub fn split_host_port(s: &str) -> Option<(&str, &str)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let port = rest[end + 1..].strip_prefix(':')?;
        return Some((&rest[..end], port));
    }
    let i = s.rfind(':')?;
    let (host, port) = (&s[..i], &s[i + 1..]);
    if host.contains(':') {
        return None;
    }
    Some((host, port))
}

pub fn normalize_host(h: &str) -> String {
    h.trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// The host, as rules and the ledger write it.
pub fn show(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(s: &str) -> HostRule {
        s.parse().unwrap()
    }

    #[test]
    fn parses() {
        assert_eq!(rule("API.Anthropic.com:443").host, "api.anthropic.com");
        assert_eq!(rule("host:*").port, None);
        assert_eq!(rule("[::1]:8080").host, "::1");
        assert_eq!(rule("[::1]:8080").to_string(), "[::1]:8080");
        for bad in [
            "example.com",
            ":443",
            "a.com:0",
            "a.com:x",
            "a*b.com:1",
            "*:443",
            "a b:1",
        ] {
            assert!(bad.parse::<HostRule>().is_err(), "{bad}");
        }
    }

    #[test]
    fn matches() {
        assert!(rule("api.anthropic.com:443").matches("API.anthropic.com.", 443));
        assert!(!rule("api.anthropic.com:443").matches("api.anthropic.com", 80));
        assert!(!rule("api.anthropic.com:443").matches("evil-api.anthropic.com", 443));
        assert!(rule("*.crates.io:443").matches("index.crates.io", 443));
        assert!(!rule("*.crates.io:443").matches("crates.io", 443));
        assert!(!rule("*.crates.io:443").matches("evilcrates.io", 443));
        assert!(rule("localhost:*").matches("localhost", 9));
        assert!(rule("127.0.0.1:8080").matches("127.0.0.1", 8080));
        assert!(!rule("*.0.0.1:8080").matches("127.0.0.1", 8080));
        assert!(valid_host("api.example.com"));
        assert!(!valid_host("evil\x1b[31m.com"));
        assert!(!valid_host("evil\r\n.com"));
        assert!(!valid_host(""));
    }
}
