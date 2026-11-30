//! The HTTP client rule: TLS through rustls with ring and the system's
//! certificates, and plain HTTP only to this machine.

/// A client builder with this crate's TLS setup and `user_agent`. The caller
/// adds its own timeouts and redirect policy.
pub(crate) fn builder(user_agent: &str) -> reqwest::ClientBuilder {
    // reqwest is built without a crypto provider of its own; ring is
    // installed for the process. One installed before stays, hence the
    // ignored result.
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder().user_agent(user_agent)
}

/// Whether requests may go to `url`: `https://`, or plain `http://` to this
/// machine only (`127.0.0.1`, `localhost`, `[::1]`, with an optional port).
pub fn allowed_url(url: &str) -> bool {
    url.starts_with("https://") || is_loopback_http(url)
}

/// Whether `url` is plain HTTP to this machine: a loopback host, an
/// optional port, and no user part that could hide another host.
fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    };
    !authority.contains('@') && matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

#[cfg(test)]
mod tests {
    use super::allowed_url;
    #[test]
    fn https_or_loopback_http_only() {
        assert!(allowed_url("https://api.example"));
        assert!(allowed_url("http://127.0.0.1:8080/x"));
        assert!(allowed_url("http://[::1]/x"));
        assert!(!allowed_url("http://example.com"));
        assert!(!allowed_url("http://127.0.0.1.example.com"));
        assert!(!allowed_url("http://user@127.0.0.1/"));
    }
}
