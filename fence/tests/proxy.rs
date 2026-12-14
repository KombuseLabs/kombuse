//! `fence proxy`: the proxy alone on a Unix socket, run as a program, as a
//! caller that brings its own box (such as a microVM) runs it. No network: the
//! only host reached is an echo server on this machine's loopback.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fence-proxy-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut conn = conn;
                let mut buf = [0u8; 1024];
                while let Ok(n) = conn.read(&mut buf) {
                    if n == 0 || conn.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

/// `fence proxy` in `dir`, listening on `p.sock`, with stdin a pipe; returns
/// once its ready line is read.
fn start(dir: &Path, args: &[&str]) -> Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fence"))
        .args([
            "proxy",
            "--listen",
            "unix:p.sock",
            "--ledger",
            "ledger.jsonl",
        ])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "listening unix:p.sock\n");
    child
}

/// Sends a request head and reads the answer's head.
fn ask(dir: &Path, request: &str) -> (String, UnixStream) {
    let mut stream = UnixStream::connect(dir.join("p.sock")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap() == 0 {
            break;
        }
        head.push(byte[0]);
    }
    (String::from_utf8(head).unwrap(), stream)
}

fn lines(dir: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir.join("ledger.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn it_tunnels_what_the_rules_allow_refuses_the_rest_and_ends_when_stdin_closes() {
    let dir = dir("tunnel");
    let echo = echo_server();
    let mut child = start(&dir, &["--net", &format!("127.0.0.1:{echo}")]);

    let (head, mut stream) = ask(&dir, &format!("CONNECT 127.0.0.1:{echo} HTTP/1.1\r\n\r\n"));
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    stream.write_all(b"ping").unwrap();
    let mut buf = [0u8; 4];
    stream.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ping");
    drop(stream);

    let (head, _) = ask(&dir, "CONNECT example.com:443 HTTP/1.1\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");

    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stdout.is_empty(), "nothing after the ready line");
    assert!(!dir.join("p.sock").exists(), "the socket is gone");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fence: refused example.com:443: not in net.allow"),
        "{stderr}"
    );

    let lines = lines(&dir);
    assert_eq!(lines.len(), 2, "{lines:?}");
    for line in &lines {
        assert_eq!(line["v"], 1);
        assert_eq!(line["kind"], "net");
        assert_eq!(line["via"], "connect");
        assert!(line["ts"].is_string());
    }
    assert_eq!(lines[0]["host"], "127.0.0.1");
    assert_eq!(lines[0]["port"], echo);
    assert_eq!(lines[0]["decision"], "allow");
    assert_eq!(lines[1]["host"], "example.com");
    assert_eq!(lines[1]["decision"], "deny");
}

#[test]
fn a_name_of_this_machine_is_refused_unless_a_rule_names_its_address() {
    let dir = dir("address");
    let echo = echo_server();
    let mut child = start(&dir, &["--net", &format!("localhost:{echo}")]);
    let (head, _) = ask(&dir, &format!("CONNECT localhost:{echo} HTTP/1.1\r\n\r\n"));
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    drop(child.stdin.take());
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let lines = lines(&dir);
    assert_eq!(lines[0]["decision"], "deny");
    assert!(
        lines[0]["error"]
            .as_str()
            .unwrap()
            .starts_with("non-public address "),
        "{lines:?}"
    );
}

#[test]
fn sigterm_ends_it_with_0() {
    let dir = dir("sigterm");
    let child = start(&dir, &[]);
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!dir.join("p.sock").exists());
}

#[test]
fn it_refuses_what_it_cannot_take_before_the_ready_line() {
    let dir = dir("refuses");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_fence"))
            .arg("proxy")
            .args(args)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    // A command line or a rule it refuses: 2.
    assert_eq!(run(&["--listen", "tcp:127.0.0.1:1"]).status.code(), Some(2));
    assert_eq!(run(&["--listen", "unix:"]).status.code(), Some(2));
    assert_eq!(
        run(&["--listen", "unix:p.sock", "--net", "no-port"])
            .status
            .code(),
        Some(2)
    );
    // A file where the socket would go, a ledger it cannot open: 1.
    std::fs::write(dir.join("taken"), b"").unwrap();
    let output = run(&["--listen", "unix:taken"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let output = run(&["--listen", "unix:p.sock", "--ledger", "no/such/dir/l.jsonl"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(!dir.join("p.sock").exists());
}

#[test]
fn learn_mode_lets_names_through_but_not_to_this_machine() {
    let dir = dir("learn");
    let echo = echo_server();
    let mut child = start(&dir, &["--learn"]);
    let (head, _) = ask(&dir, &format!("CONNECT 127.0.0.1:{echo} HTTP/1.1\r\n\r\n"));
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    let (head, _) = ask(&dir, &format!("CONNECT localhost:{echo} HTTP/1.1\r\n\r\n"));
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    drop(child.stdin.take());
    assert_eq!(child.wait().unwrap().code(), Some(0));
    for line in lines(&dir) {
        assert_eq!(line["decision"], "deny", "{line}");
        assert!(
            line["error"]
                .as_str()
                .unwrap()
                .starts_with("non-public address"),
            "{line}"
        );
    }
}

#[test]
fn an_address_rule_opens_its_own_port_only() {
    let dir = dir("pair");
    let echo = echo_server();
    let mut child = start(
        &dir,
        &[
            "--net",
            "127.0.0.1:1",
            "--net",
            &format!("localhost:{echo}"),
        ],
    );
    let (head, _) = ask(&dir, &format!("CONNECT localhost:{echo} HTTP/1.1\r\n\r\n"));
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    drop(child.stdin.take());
    assert_eq!(child.wait().unwrap().code(), Some(0));
}
