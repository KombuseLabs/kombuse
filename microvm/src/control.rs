//! A running Firecracker VM's API, for the programs that list and measure
//! machines ([`crate::machines`], [`crate::monitor`]): its state, pausing
//! and resuming it, and its balloon, through which the guest says how much
//! of its memory it uses and gives memory back to the host.
//!
//! Firecracker serves its API as HTTP/1.1 on a Unix socket in the run's
//! directory ([`SOCKET`]); a notice names it (`control`). Every request
//! here is bounded by [`TIMEOUT`]; a VM that does not answer in time is an
//! error, never a guess. libkrun has no such API: its machines have none.
//!
//! ```
//! use microvm::control;
//!
//! let stats = br#"{"target_mib":0,"actual_mib":0,"total_memory":1073741824,"available_memory":805306368,"free_memory":536870912,"disk_caches":134217728}"#;
//! let balloon = control::Balloon::from_json(stats).unwrap();
//! assert_eq!(balloon.total_kib, Some(1024 * 1024));
//! assert_eq!(balloon.available_kib, Some(768 * 1024));
//! assert_eq!(balloon.actual_mib, 0);
//! ```

use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;

/// The API socket's name in a Firecracker run's directory.
pub const SOCKET: &str = "api.sock";

/// How long one request may take.
pub const TIMEOUT: Duration = Duration::from_millis(1500);

/// The most bytes of an answer read.
const MAX_ANSWER: usize = 64 * 1024;

/// The guest's memory as its balloon reports it, and the balloon's size.
/// A statistic the guest did not report is absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Balloon {
    /// What the balloon is asked to hold, in MiB.
    pub target_mib: u64,
    /// What it holds now, in MiB: memory taken from the guest and given
    /// back to the host.
    pub actual_mib: u64,
    /// The guest's memory, in KiB (`total_memory`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_kib: Option<u64>,
    /// What the guest could still give out without swapping, in KiB
    /// (`available_memory`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_kib: Option<u64>,
    /// What the guest uses for nothing, in KiB (`free_memory`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_kib: Option<u64>,
    /// Its page cache, in KiB (`disk_caches`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_kib: Option<u64>,
}

impl Balloon {
    /// Reads Firecracker's `GET /balloon/statistics` answer.
    pub fn from_json(bytes: &[u8]) -> io::Result<Balloon> {
        let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the balloon's statistics are no JSON",
            )
        })?;
        let kib = |name: &str| {
            value
                .get(name)
                .and_then(serde_json::Value::as_u64)
                .map(|b| b >> 10)
        };
        Ok(Balloon {
            target_mib: value["target_mib"].as_u64().unwrap_or(0),
            actual_mib: value["actual_mib"].as_u64().unwrap_or(0),
            total_kib: kib("total_memory"),
            available_kib: kib("available_memory"),
            free_kib: kib("free_memory"),
            cache_kib: kib("disk_caches"),
        })
    }
}

/// One request; the answer's status and body.
fn request(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> io::Result<(u16, Vec<u8>)> {
    let short = crate::socket::Short::of(socket)?;
    let mut stream = UnixStream::connect(short.path())?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let body = body.unwrap_or("");
    let whole = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(whole.as_bytes())?;
    let mut reader = BufReader::new(stream.take(MAX_ANSWER as u64));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let status: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Firecracker's answer has no status",
            )
        })?;
    let mut length = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut answer = vec![0; length.min(MAX_ANSWER)];
    reader.read_exact(&mut answer)?;
    Ok((status, answer))
}

/// `Ok` for a 2xx answer, else an error with Firecracker's fault message.
fn done(socket: &Path, method: &str, path: &str, body: Option<&str>) -> io::Result<Vec<u8>> {
    let (status, answer) = request(socket, method, path, body)?;
    if (200..300).contains(&status) {
        return Ok(answer);
    }
    let fault = serde_json::from_slice::<serde_json::Value>(&answer)
        .ok()
        .and_then(|v| v["fault_message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("status {status}"));
    Err(io::Error::other(format!(
        "Firecracker refused {method} {path}: {fault}"
    )))
}

/// The VM's state as Firecracker names it: `Running`, `Paused` or `Not started`.
pub fn state(socket: &Path) -> io::Result<String> {
    let answer = done(socket, "GET", "/", None)?;
    serde_json::from_slice::<serde_json::Value>(&answer)
        .ok()
        .and_then(|v| v["state"].as_str().map(str::to_owned))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Firecracker named no state"))
}

/// Stops the VM's processors; its memory stays as it is.
pub fn pause(socket: &Path) -> io::Result<()> {
    done(socket, "PATCH", "/vm", Some(r#"{"state":"Paused"}"#)).map(|_| ())
}

/// Lets a paused VM's processors run again.
pub fn resume(socket: &Path) -> io::Result<()> {
    done(socket, "PATCH", "/vm", Some(r#"{"state":"Resumed"}"#)).map(|_| ())
}

/// The balloon's size and the guest's memory.
pub fn balloon(socket: &Path) -> io::Result<Balloon> {
    Balloon::from_json(&done(socket, "GET", "/balloon/statistics", None)?)
}

/// Asks the balloon to hold `mib`: inflating takes memory from the guest
/// and gives it back to the host, deflating returns it to the guest.
pub fn set_balloon(socket: &Path, mib: u64) -> io::Result<()> {
    done(
        socket,
        "PATCH",
        "/balloon",
        Some(&format!(r#"{{"amount_mib":{mib}}}"#)),
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// A stand-in API that answers each connection with `answers` in turn
    /// and keeps what was asked.
    fn serve(socket: &Path, answers: Vec<String>) -> std::thread::JoinHandle<Vec<String>> {
        let listener = UnixListener::bind(socket).unwrap();
        std::thread::spawn(move || {
            let mut asked = Vec::new();
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                // Until the head and the body its length names are in.
                let mut got = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let n = stream.read(&mut buffer).unwrap();
                    got.extend_from_slice(&buffer[..n]);
                    let text = String::from_utf8_lossy(&got).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("Content-Length: "))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if body.len() >= length {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                asked.push(String::from_utf8_lossy(&got).into_owned());
                stream.write_all(answer.as_bytes()).unwrap();
            }
            asked
        })
    }

    fn answer(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} \r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn requests_are_sent_and_answers_read_as_firecracker_gives_them() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(SOCKET);
        let server = serve(
            &socket,
            vec![
                answer(200, r#"{"id":"x","state":"Running","app_name":"fc"}"#),
                "HTTP/1.1 204 \r\n\r\n".to_owned(),
                answer(400, r#"{"fault_message":"not supported"}"#),
                answer(
                    200,
                    r#"{"target_mib":256,"actual_mib":128,"available_memory":1073741824}"#,
                ),
            ],
        );
        assert_eq!(state(&socket).unwrap(), "Running");
        pause(&socket).unwrap();
        let refused = set_balloon(&socket, 64).unwrap_err().to_string();
        assert!(refused.contains("not supported"), "{refused}");
        let b = balloon(&socket).unwrap();
        assert_eq!(
            (b.target_mib, b.actual_mib, b.available_kib),
            (256, 128, Some(1 << 20))
        );
        assert_eq!(b.total_kib, None, "not reported: absent");
        let asked = server.join().unwrap();
        assert!(asked[0].starts_with("GET / HTTP/1.1"));
        assert!(
            asked[1].starts_with("PATCH /vm HTTP/1.1")
                && asked[1].ends_with(r#"{"state":"Paused"}"#)
        );
        assert!(asked[2].ends_with(r#"{"amount_mib":64}"#));
        assert!(asked[3].starts_with("GET /balloon/statistics"));
    }

    #[test]
    fn a_vm_that_does_not_answer_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(SOCKET);
        let _listener = UnixListener::bind(&socket).unwrap();
        let started = std::time::Instant::now();
        assert!(state(&socket).is_err());
        assert!(started.elapsed() < TIMEOUT * 3);
        assert!(state(&dir.path().join("none.sock")).is_err());
    }
}
