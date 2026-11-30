//! What the updaters accept as a URL.

use std::net::IpAddr;

use tauri::Url;

/// HTTPS, or plain HTTP to this machine (a test feed).
pub(crate) fn require_secure(url: &Url) -> Result<(), String> {
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback(url) => Ok(()),
        _ => Err(format!(
            "{url}: only HTTPS (or HTTP to this machine) is allowed"
        )),
    }
}

/// The host is `localhost` or a loopback address.
pub(crate) fn is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secure(url: &str) -> bool {
        require_secure(&Url::parse(url).unwrap()).is_ok()
    }

    #[test]
    fn https_or_loopback_only() {
        assert!(secure("https://kombuse.dev"));
        assert!(secure("http://127.0.0.1:8787"));
        assert!(secure("http://localhost:8787/x"));
        assert!(secure("http://[::1]:8787"));
        assert!(!secure("http://kombuse.dev"));
        assert!(!secure("http://127.0.0.1.example.com"));
        assert!(!secure("file:///etc/passwd"));
        assert!(!secure("ftp://kombuse.dev"));
    }
}
