//! The proxy: the box's only way out.
//!
//! The box has its own network namespace with nothing but `lo`. Its
//! command gets `HTTPS_PROXY` and friends pointing at `127.0.0.1:<port>`
//! inside the box, where a socket listens that fence accepts on from the
//! outside (see [`crate::fdpass`]). Clients that honour the variables
//! (Claude Code, curl, git, cargo, pip, npm) ask the proxy; anything else
//! finds no route.
//!
//! - `CONNECT host:port` (HTTPS and any other TCP): fence checks the host
//!   against `net.allow`, connects from the machine, answers `200` and
//!   relays bytes both ways without looking into them (TLS stays end to
//!   end).
//! - A plain HTTP request with an absolute URL: checked the same way, then
//!   passed on as it is.
//! - A refused host gets `403 Forbidden` with a line that names fence and
//!   the policy, so the agent sees why; fence writes a ledger line and, the
//!   first time, a line on stderr.
//! - In learn mode every host is let through and those outside `net.allow`
//!   are recorded as `would-deny`.
//!
//! - **The address check.** An allowed name is resolved here, and an address
//!   of this machine or of a private network (loopback, private, link-local,
//!   unspecified, carrier-grade NAT, broadcast, unique-local) is refused
//!   unless a rule names that very address and port: a rule for a name must
//!   not reach `127.0.0.1` because its DNS says so, and a rule for
//!   `127.0.0.1:8787` opens that port, no other. The line says `deny` with
//!   `error: "non-public address <ip>"`; the client gets `403`. `fence
//!   run`'s learn mode lets everything through, these addresses too, as it
//!   always did: a person's run to find out what a command reaches for.
//!   `fence proxy`'s learn mode keeps the check: its caller's box is the
//!   boundary, and the host's loopback and network must stay out of reach.
//!
//! The same proxy runs in two places: inside `fence run`, on a TCP socket in
//! the box, and alone as `fence proxy`, on a Unix socket ([`serve_unix`]),
//! for a caller that brings its own box, such as a microVM whose port ends
//! at that socket.
//!
//! `net.loopback` ports are separate: for each, a socket listens on the
//! same port of the box's `127.0.0.1`, and fence relays its connections to
//! that port of the machine's `127.0.0.1` without looking into them, e.g.
//! to a model-API proxy that keeps the real key outside the box.

use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs,
};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::Duration;

use crate::ledger::Sink;
use crate::net::{self, HostRule};

const MAX_HEAD: usize = 64 * 1024;

/// Maximum simultaneous connections accepted by one proxy or loopback forwarder.
pub const MAX_CONNECTIONS: usize = 256;

/// Bounded queue for cleanly replying `503 Service Unavailable` to overflow
/// connections without blocking the accept loop or spawning unbounded threads.
const REJECT_QUEUE: usize = 64;

const BUSY_BODY: &str = "fence: too many connections\n";

#[derive(Clone)]
struct Slots {
    active: Arc<AtomicUsize>,
    max: usize,
}

struct Permit {
    active: Arc<AtomicUsize>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Slots {
    fn new(max: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    fn try_acquire(&self) -> Option<Permit> {
        let mut n = self.active.load(Ordering::Acquire);
        loop {
            if n >= self.max {
                return None;
            }
            match self
                .active
                .compare_exchange_weak(n, n + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    return Some(Permit {
                        active: Arc::clone(&self.active),
                    });
                }
                Err(observed) => n = observed,
            }
        }
    }
}

/// What a client asked for.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub connect: bool,
    pub host: String,
    pub port: u16,
}

/// Parses the request head up to the blank line.
pub fn parse_head(head: &[u8]) -> Result<Target, &'static str> {
    let text = std::str::from_utf8(head).map_err(|_| "the request is not text")?;
    let line = text.lines().next().ok_or("empty request")?;
    let mut parts = line.split(' ');
    let method = parts.next().ok_or("no method")?;
    let target = parts.next().ok_or("no target")?;
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = net::split_host_port(target).ok_or("CONNECT needs host:port")?;
        let port = port.parse::<u16>().map_err(|_| "bad port")?;
        let host = net::normalize_host(host);
        if !net::valid_host(&host) {
            return Err("bad host");
        }
        return Ok(Target {
            connect: true,
            host,
            port,
        });
    }
    let rest = target
        .strip_prefix("http://")
        .ok_or("only CONNECT and http:// URLs go through the proxy")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match net::split_host_port(authority) {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "bad port")?),
        None => (authority, 80),
    };
    if host.is_empty() {
        return Err("no host");
    }
    let host = net::normalize_host(host);
    if !net::valid_host(&host) {
        return Err("bad host");
    }
    Ok(Target {
        connect: false,
        host,
        port,
    })
}

/// A connection the proxy takes a request from: a TCP stream in the box, a
/// Unix stream for `fence proxy`.
pub trait Client: Read + Write + Send + Sized + 'static {
    /// A second handle on the same connection, for the other direction.
    fn duplicate(&self) -> io::Result<Self>;
    /// No more writes; the other side reads the end.
    fn close_write(&self);
    /// How long a read may wait; `None` waits for ever.
    fn read_timeout(&self, timeout: Option<Duration>);
    /// Best-effort refusal when the connection cap is reached: briefly drains
    /// the peer's opening bytes so closing does not trigger a TCP RST that
    /// discards the `503 Service Unavailable` response.
    fn reject_busy(&mut self);
}

fn send_busy<C: Client>(client: &mut C) {
    client.read_timeout(Some(Duration::from_millis(50)));
    let mut scratch = [0u8; 4096];
    let _ = client.read(&mut scratch);
    respond(client, "503 Service Unavailable", BUSY_BODY);
    client.close_write();
}

impl Client for TcpStream {
    fn duplicate(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
    fn read_timeout(&self, timeout: Option<Duration>) {
        let _ = self.set_read_timeout(timeout);
    }
    fn reject_busy(&mut self) {
        let _ = self.set_write_timeout(Some(Duration::from_millis(50)));
        send_busy(self);
    }
}

impl Client for UnixStream {
    fn duplicate(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
    fn read_timeout(&self, timeout: Option<Duration>) {
        let _ = self.set_read_timeout(timeout);
    }
    fn reject_busy(&mut self) {
        let _ = self.set_write_timeout(Some(Duration::from_millis(50)));
        send_busy(self);
    }
}

/// Whether `ip` belongs to this machine or a non-public/special-purpose
/// network rather than the public internet: loopback, private, link-local,
/// unspecified (`0.0.0.0/8`), carrier-grade NAT (`100.64.0.0/10`), multicast,
/// reserved (`240.0.0.0/4`), protocol/benchmarking ranges, unique-local
/// (`fc00::/7`), site-local (`fec0::/10`), and IPv4 embedded in IPv6
/// (mapped, compatible, NAT64, 6to4, Teredo) of any of these.
pub fn non_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b & 0xfe) == 18)
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            // IPv4-mapped (`::ffff:a.b.c.d`) and IPv4-compatible (`::a.b.c.d`).
            if let Some(v4) = v6.to_ipv4_mapped() {
                return non_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            if s[0..6] == [0, 0, 0, 0, 0, 0] {
                let o = v6.octets();
                return non_public(IpAddr::V4(Ipv4Addr::new(o[12], o[13], o[14], o[15])));
            }
            if let Some(v4) = embedded_ipv4(v6) {
                return non_public(IpAddr::V4(v4));
            }
            let first = s[0];
            (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80 || (first & 0xffc0) == 0xfec0
        }
    }
}

/// Extracts an embedded IPv4 address from NAT64 (`64:ff9b::/96`,
/// `64:ff9b:1::/48`), 6to4 (`2002::/16`), or Teredo (`2001:0000::/32`).
fn embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = v6.segments();
    let o = v6.octets();
    // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052) or local-use 64:ff9b:1::/48 (RFC 8215)
    if (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
    {
        return Some(Ipv4Addr::new(o[12], o[13], o[14], o[15]));
    }
    // 6to4 (2002::/16): IPv4 in bytes 2..6
    if s[0] == 0x2002 {
        return Some(Ipv4Addr::new(o[2], o[3], o[4], o[5]));
    }
    // Teredo (2001:0000::/32): client IPv4 is bitwise-inverted in bytes 12..16
    if s[0] == 0x2001 && s[1] == 0x0000 {
        return Some(Ipv4Addr::new(!o[12], !o[13], !o[14], !o[15]));
    }
    None
}

/// Validates plain-HTTP `Host:` headers and rejects unchecked pipelined bytes.
fn validate_plain_http(head: &[u8], rest: &[u8], target: &Target) -> Result<(), &'static str> {
    let text = std::str::from_utf8(head).map_err(|_| "the request is not text")?;
    let mut host_seen = false;
    let mut has_body = false;
    for line in text.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("host") {
            if host_seen {
                return Err("duplicate Host header");
            }
            host_seen = true;
            if !same_authority(value, target) {
                return Err("Host header does not match target");
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            if value.parse::<u64>().map_or(true, |n| n > 0) {
                has_body = true;
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            has_body = true;
        }
    }
    if !rest.is_empty() && !has_body {
        return Err("pipelined requests are not allowed");
    }
    Ok(())
}

fn same_authority(value: &str, target: &Target) -> bool {
    let (host, port) = match net::split_host_port(value) {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(p) => (h, p),
            Err(_) => return false,
        },
        None => (value, 80),
    };
    net::normalize_host(host) == target.host && port == target.port
}

/// Whether a rule explicitly names `ip` and `port` themselves (never via a wildcard suffix).
fn names_address(rules: &[HostRule], ip: IpAddr, port: u16) -> bool {
    let ip = ip.to_string();
    rules
        .iter()
        .any(|r| !r.host.starts_with("*.") && r.port.is_none_or(|p| p == port) && r.host == ip)
}

/// The addresses of `host:port` the proxy may connect to: the public ones,
/// and those a rule names with this port; all of them when `check` is
/// off. `Err` holds the first address refused when none is left.
fn addresses(
    host: &str,
    port: u16,
    rules: &[HostRule],
    check: bool,
) -> io::Result<Result<Vec<SocketAddr>, IpAddr>> {
    let mut kept = Vec::new();
    let mut refused = None;
    for address in (host, port).to_socket_addrs()? {
        let ip = address.ip();
        if !check || !non_public(ip) || names_address(rules, ip, port) {
            kept.push(address);
        } else {
            refused.get_or_insert(ip);
        }
    }
    Ok(match (kept.is_empty(), refused) {
        (true, Some(ip)) => Err(ip),
        _ => Ok(kept),
    })
}

/// Reads until the end of the head; returns head and what followed it.
fn read_head<C: Client>(s: &mut C) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            let rest = buf.split_off(i + 4);
            return Ok((buf, rest));
        }
        if buf.len() > MAX_HEAD {
            return Err(io::Error::other("request head too large"));
        }
        let n = s.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn respond<C: Client>(s: &mut C, status: &str, body: &str) {
    let _ = write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn connect(addresses: &[SocketAddr]) -> io::Result<TcpStream> {
    let mut last = io::Error::other("the name resolved to no address");
    for addr in addresses {
        match TcpStream::connect_timeout(addr, Duration::from_secs(15)) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Copies both ways until both sides are done.
pub fn relay<C: Client>(client: C, upstream: TcpStream) {
    let (Ok(mut c_read), Ok(mut u_write)) = (client.duplicate(), upstream.try_clone()) else {
        return;
    };
    let mut u_read = upstream;
    let mut c_write = client;
    let Ok(back) = thread::Builder::new().spawn(move || {
        let _ = io::copy(&mut u_read, &mut c_write);
        c_write.close_write();
    }) else {
        return;
    };
    let _ = io::copy(&mut c_read, &mut u_write);
    let _ = u_write.shutdown(Shutdown::Write);
    let _ = back.join();
}

/// Whether the address check holds in learn mode too.
#[derive(Clone, Copy)]
enum Learn {
    /// `fence run`: learn mode lets every address through.
    Open,
    /// `fence proxy`: learn mode lets every name through, the check stays.
    Checked,
}

fn handle<C: Client>(
    mut client: C,
    rules: &[HostRule],
    learn: bool,
    learn_kind: Learn,
    sink: &Sink,
) {
    client.read_timeout(Some(Duration::from_secs(30)));
    let Ok((head, rest)) = read_head(&mut client) else {
        return;
    };
    let target = match parse_head(&head) {
        Ok(t) => t,
        Err(why) => {
            respond(&mut client, "400 Bad Request", &format!("fence: {why}\n"));
            return;
        }
    };
    if !target.connect
        && let Err(why) = validate_plain_http(&head, &rest, &target)
    {
        respond(&mut client, "400 Bad Request", &format!("fence: {why}\n"));
        return;
    }
    let via = if target.connect { "connect" } else { "http" };
    let listed = net::allowed(rules, &target.host, target.port);
    let shown = net::show(&target.host, target.port);
    if !listed && !learn {
        sink.net(&target.host, target.port, via, "deny", None);
        respond(
            &mut client,
            "403 Forbidden",
            &format!("fence: {shown} is not in the policy's net.allow\n"),
        );
        return;
    }
    let decision = if listed { "allow" } else { "would-deny" };
    let check = !learn || matches!(learn_kind, Learn::Checked);
    let found = match addresses(&target.host, target.port, rules, check) {
        Ok(Ok(found)) => found,
        Ok(Err(ip)) => {
            let why = format!("non-public address {ip}");
            sink.net(&target.host, target.port, via, "deny", Some(&why));
            respond(
                &mut client,
                "403 Forbidden",
                &format!(
                    "fence: {shown} resolves to the {why}; only a rule naming it lets it through\n"
                ),
            );
            return;
        }
        Err(e) => {
            sink.net(
                &target.host,
                target.port,
                via,
                decision,
                Some(&e.to_string()),
            );
            respond(
                &mut client,
                "502 Bad Gateway",
                &format!("fence: cannot resolve {shown}: {e}\n"),
            );
            return;
        }
    };
    let mut upstream = match connect(&found) {
        Ok(u) => u,
        Err(e) => {
            sink.net(
                &target.host,
                target.port,
                via,
                decision,
                Some(&e.to_string()),
            );
            respond(
                &mut client,
                "502 Bad Gateway",
                &format!("fence: cannot reach {shown}: {e}\n"),
            );
            return;
        }
    };
    sink.net(&target.host, target.port, via, decision, None);
    client.read_timeout(None);
    if target.connect {
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .is_err()
        {
            return;
        }
    } else if upstream.write_all(&head).is_err() {
        return;
    }
    if !rest.is_empty() && upstream.write_all(&rest).is_err() {
        return;
    }
    relay(client, upstream);
}

fn spawn_rejecter<C: Client>() -> Option<SyncSender<C>> {
    let (tx, rx) = mpsc::sync_channel::<C>(REJECT_QUEUE);
    thread::Builder::new()
        .spawn(move || {
            while let Ok(mut client) = rx.recv() {
                client.reject_busy();
            }
        })
        .ok()?;
    Some(tx)
}

fn dispatch<C: Client>(
    client: C,
    slots: &Slots,
    reject_tx: Option<&SyncSender<C>>,
    rules: &Arc<Vec<HostRule>>,
    learn: bool,
    learn_kind: Learn,
    sink: &Arc<Sink>,
) {
    let Some(permit) = slots.try_acquire() else {
        if let Some(tx) = reject_tx {
            let _ = tx.try_send(client);
        }
        return;
    };
    let (rules, sink) = (Arc::clone(rules), Arc::clone(sink));
    if thread::Builder::new()
        .spawn(move || {
            let _permit = permit;
            handle(client, &rules, learn, learn_kind, &sink);
        })
        .is_err()
    {
        // Spawn failed: `permit` was moved into the closure and dropped on Err.
    }
}

/// Accepts the proxy's connections until the listener closes, capped at
/// [`MAX_CONNECTIONS`] simultaneous connections.
pub fn serve(listener: TcpListener, rules: Arc<Vec<HostRule>>, learn: bool, sink: Arc<Sink>) {
    serve_with_limit(listener, rules, learn, sink, MAX_CONNECTIONS);
}

fn serve_with_limit(
    listener: TcpListener,
    rules: Arc<Vec<HostRule>>,
    learn: bool,
    sink: Arc<Sink>,
    max_connections: usize,
) {
    let slots = Slots::new(max_connections);
    let reject_tx = spawn_rejecter();
    for conn in listener.incoming() {
        let Ok(client) = conn else { continue };
        dispatch(
            client,
            &slots,
            reject_tx.as_ref(),
            &rules,
            learn,
            Learn::Open,
            &sink,
        );
    }
}

/// `fence proxy`: accepts on a Unix socket until the listener closes, capped at
/// [`MAX_CONNECTIONS`] simultaneous connections. Its learn mode keeps the
/// address check.
pub fn serve_unix(listener: UnixListener, rules: Arc<Vec<HostRule>>, learn: bool, sink: Arc<Sink>) {
    serve_unix_with_limit(listener, rules, learn, sink, MAX_CONNECTIONS);
}

fn serve_unix_with_limit(
    listener: UnixListener,
    rules: Arc<Vec<HostRule>>,
    learn: bool,
    sink: Arc<Sink>,
    max_connections: usize,
) {
    let slots = Slots::new(max_connections);
    let reject_tx = spawn_rejecter();
    for conn in listener.incoming() {
        let Ok(client) = conn else { continue };
        dispatch(
            client,
            &slots,
            reject_tx.as_ref(),
            &rules,
            learn,
            Learn::Checked,
            &sink,
        );
    }
}

/// Relays a `net.loopback` port of the box to the same port of the
/// machine's loopback, capped at [`MAX_CONNECTIONS`] simultaneous connections.
pub fn forward(listener: TcpListener, port: u16, sink: Arc<Sink>) {
    forward_with_limit(listener, port, sink, MAX_CONNECTIONS);
}

fn forward_with_limit(listener: TcpListener, port: u16, sink: Arc<Sink>, max_connections: usize) {
    let slots = Slots::new(max_connections);
    let target = SocketAddr::from(([127, 0, 0, 1], port));
    for conn in listener.incoming() {
        let Ok(client) = conn else { continue };
        let Some(permit) = slots.try_acquire() else {
            sink.net(
                "127.0.0.1",
                port,
                "loopback",
                "deny",
                Some("too many connections"),
            );
            continue;
        };
        let sink = Arc::clone(&sink);
        let _ = thread::Builder::new().spawn(move || {
            let _permit = permit;
            match TcpStream::connect_timeout(&target, Duration::from_secs(15)) {
                Ok(upstream) => {
                    sink.net("127.0.0.1", port, "loopback", "allow", None);
                    relay(client, upstream);
                }
                Err(e) => sink.net("127.0.0.1", port, "loopback", "allow", Some(&e.to_string())),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads() {
        assert_eq!(
            parse_head(b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: x\r\n\r\n").unwrap(),
            Target {
                connect: true,
                host: "api.anthropic.com".into(),
                port: 443
            }
        );
        assert_eq!(
            parse_head(b"GET http://Example.com/x?y HTTP/1.1\r\n\r\n").unwrap(),
            Target {
                connect: false,
                host: "example.com".into(),
                port: 80
            }
        );
        assert_eq!(
            parse_head(b"GET http://user@[::1]:8080/ HTTP/1.1\r\n\r\n")
                .unwrap()
                .port,
            8080
        );
        assert!(parse_head(b"GET /relative HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_head(b"CONNECT nohost HTTP/1.1\r\n\r\n").is_err());
    }

    fn echo_server() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        thread::spawn(move || {
            for c in l.incoming().flatten() {
                thread::spawn(move || {
                    let mut c = c;
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = c.read(&mut buf) {
                        if n == 0 || c.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        port
    }

    fn proxy(rules: &[&str], learn: bool) -> (u16, Arc<Sink>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let rules = Arc::new(rules.iter().map(|r| r.parse().unwrap()).collect());
        let sink = Arc::new(Sink::open(None).unwrap());
        let s = sink.clone();
        thread::spawn(move || serve(l, rules, learn, s));
        (port, sink)
    }

    fn ask(proxy: u16, line: &str) -> (String, TcpStream) {
        let mut s = TcpStream::connect(("127.0.0.1", proxy)).unwrap();
        s.write_all(line.as_bytes()).unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 1];
        while !got.ends_with(b"\r\n\r\n") {
            if s.read(&mut b).unwrap() == 0 {
                break;
            }
            got.push(b[0]);
        }
        (String::from_utf8(got).unwrap(), s)
    }

    #[test]
    fn connect_allowed_and_denied() {
        let echo = echo_server();
        let (p, sink) = proxy(&[&format!("127.0.0.1:{echo}")], false);
        let (head, mut s) = ask(p, &format!("CONNECT 127.0.0.1:{echo} HTTP/1.1\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        s.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        let (head, _) = ask(p, "CONNECT example.com:443 HTTP/1.1\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        let st = sink.stats();
        assert_eq!((st.allowed, st.denied), (1, 1));
    }

    #[test]
    fn addresses_of_this_machine_and_private_networks_are_not_public() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "100.64.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(non_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "140.82.121.4", "100.128.0.1", "2606:4700::1111"] {
            assert!(!non_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn a_name_that_resolves_to_this_machine_is_refused_unless_its_address_is_named() {
        let echo = echo_server();
        let (p, sink) = proxy(&[&format!("localhost:{echo}")], false);
        let (head, _) = ask(p, &format!("CONNECT localhost:{echo} HTTP/1.1\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        assert_eq!(sink.stats().denied, 1);

        let (p, _) = proxy(
            &[&format!("localhost:{echo}"), &format!("127.0.0.1:{echo}")],
            false,
        );
        let (head, _) = ask(p, &format!("CONNECT localhost:{echo} HTTP/1.1\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");

        // A rule for the address on another port opens that port only.
        let (p, _) = proxy(&["127.0.0.1:1", &format!("localhost:{echo}")], false);
        let (head, _) = ask(p, &format!("CONNECT localhost:{echo} HTTP/1.1\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    }

    #[test]
    fn learn_lets_through_and_records() {
        let echo = echo_server();
        let (p, sink) = proxy(&[], true);
        let (head, _) = ask(p, &format!("CONNECT 127.0.0.1:{echo} HTTP/1.1\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let st = sink.stats();
        assert_eq!((st.allowed, st.denied, st.would_deny), (0, 0, 1));
    }

    fn proxy_with_limit(rules: &[&str], max_connections: usize) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let rules = Arc::new(rules.iter().map(|r| r.parse().unwrap()).collect());
        let sink = Arc::new(Sink::open(None).unwrap());
        thread::spawn(move || serve_with_limit(l, rules, false, sink, max_connections));
        port
    }

    fn ask_unix(path: &std::path::Path, line: &str) -> (String, UnixStream) {
        let mut s = UnixStream::connect(path).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(line.as_bytes()).unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 1];
        while !got.ends_with(b"\r\n\r\n") {
            if s.read(&mut b).unwrap() == 0 {
                break;
            }
            got.push(b[0]);
        }
        (String::from_utf8(got).unwrap(), s)
    }

    #[test]
    fn tcp_proxy_enforces_connection_limit_and_recovers() {
        let echo = echo_server();
        let p = proxy_with_limit(&[&format!("127.0.0.1:{echo}")], 2);
        let req = format!("CONNECT 127.0.0.1:{echo} HTTP/1.1\r\n\r\n");

        let (h1, s1) = ask(p, &req);
        let (h2, _s2) = ask(p, &req);
        assert!(h1.starts_with("HTTP/1.1 200"), "{h1}");
        assert!(h2.starts_with("HTTP/1.1 200"), "{h2}");

        // Third simultaneous connection must be refused immediately with 503.
        let (h3, _) = ask(p, &req);
        assert!(h3.starts_with("HTTP/1.1 503"), "{h3}");

        // Closing one active tunnel releases its permit so a new connection succeeds.
        drop(s1);
        let mut recovered = false;
        for _ in 0..40 {
            let (h4, _) = ask(p, &req);
            if h4.starts_with("HTTP/1.1 200") {
                recovered = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(recovered, "proxy did not release slot after tunnel closed");
    }

    #[test]
    fn unix_proxy_enforces_connection_limit_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("p.sock");
        let echo = echo_server();
        let l = UnixListener::bind(&sock).unwrap();
        let rules = Arc::new(vec![format!("127.0.0.1:{echo}").parse().unwrap()]);
        let sink = Arc::new(Sink::open(None).unwrap());
        thread::spawn(move || serve_unix_with_limit(l, rules, false, sink, 2));

        let req = format!("CONNECT 127.0.0.1:{echo} HTTP/1.1\r\n\r\n");
        let (h1, s1) = ask_unix(&sock, &req);
        let (h2, _s2) = ask_unix(&sock, &req);
        assert!(h1.starts_with("HTTP/1.1 200"), "{h1}");
        assert!(h2.starts_with("HTTP/1.1 200"), "{h2}");

        let (h3, _) = ask_unix(&sock, &req);
        assert!(h3.starts_with("HTTP/1.1 503"), "{h3}");

        drop(s1);
        let mut recovered = false;
        for _ in 0..40 {
            let (h4, _) = ask_unix(&sock, &req);
            if h4.starts_with("HTTP/1.1 200") {
                recovered = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            recovered,
            "unix proxy did not release slot after tunnel closed"
        );
    }

    #[test]
    fn loopback_forward_enforces_connection_limit_and_recovers() {
        let echo = echo_server();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let fwd_port = l.local_addr().unwrap().port();
        let sink = Arc::new(Sink::open(None).unwrap());
        let s_ref = Arc::clone(&sink);
        thread::spawn(move || forward_with_limit(l, echo, s_ref, 2));

        let mut c1 = TcpStream::connect(("127.0.0.1", fwd_port)).unwrap();
        c1.write_all(b"aa").unwrap();
        let mut b1 = [0u8; 2];
        c1.read_exact(&mut b1).unwrap();
        assert_eq!(&b1, b"aa");

        let mut c2 = TcpStream::connect(("127.0.0.1", fwd_port)).unwrap();
        c2.write_all(b"bb").unwrap();
        let mut b2 = [0u8; 2];
        c2.read_exact(&mut b2).unwrap();
        assert_eq!(&b2, b"bb");

        // Third simultaneous connection is rejected immediately (EOF on read).
        let mut c3 = TcpStream::connect(("127.0.0.1", fwd_port)).unwrap();
        c3.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut b3 = [0u8; 1];
        assert_eq!(c3.read(&mut b3).unwrap(), 0);
        assert_eq!(sink.stats().denied, 1);

        drop(c1);
        let mut recovered = false;
        for _ in 0..40 {
            let mut c4 = TcpStream::connect(("127.0.0.1", fwd_port)).unwrap();
            c4.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            if c4.write_all(b"cc").is_ok() {
                let mut b4 = [0u8; 2];
                if c4.read_exact(&mut b4).is_ok() && &b4 == b"cc" {
                    recovered = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            recovered,
            "forwarder did not release slot after connection closed"
        );
    }

    #[test]
    fn zero_connection_limit_refuses_immediately() {
        let p = proxy_with_limit(&["example.com:443"], 0);
        let (head, _) = ask(p, "CONNECT example.com:443 HTTP/1.1\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    }

    #[test]
    fn non_public_blocks_special_ipv4_and_embedded_ipv6_ranges() {
        for blocked in [
            "0.1.2.3",
            "100.64.0.1",
            "192.0.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "::127.0.0.1",
            "::ffff:127.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::10.0.0.1",
            "2002:7f00:0001::1",
            "2001:0000:4136:e378:8000:63bf:80ff:fffe", // Teredo for 127.0.0.1
            "fec0::1",
            "ff02::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(non_public(ip), "expected non_public({blocked}) == true");
        }
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "2606:4700:4700::1111",
            "64:ff9b::1.1.1.1",
        ] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(!non_public(ip), "expected non_public({public}) == false");
        }
    }

    #[test]
    fn parse_head_rejects_control_bytes_and_plain_http_validates_host_header() {
        assert!(parse_head(b"CONNECT evil\x1b[31m.com:443 HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_head(b"GET http://evil\x07.com/ HTTP/1.1\r\n\r\n").is_err());

        let t = parse_head(b"GET http://example.com/ HTTP/1.1\r\nHost: evil.com\r\n\r\n").unwrap();
        assert!(
            validate_plain_http(
                b"GET http://example.com/ HTTP/1.1\r\nHost: evil.com\r\n\r\n",
                b"",
                &t
            )
            .is_err()
        );
        assert!(
            validate_plain_http(
                b"GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\nHost: evil.com\r\n\r\n",
                b"",
                &t
            )
            .is_err()
        );
        assert!(
            validate_plain_http(
                b"GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n",
                b"GET http://evil.com/ HTTP/1.1\r\n\r\n",
                &t
            )
            .is_err()
        );
        assert!(
            validate_plain_http(
                b"GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n",
                b"",
                &t
            )
            .is_ok()
        );
    }
}
