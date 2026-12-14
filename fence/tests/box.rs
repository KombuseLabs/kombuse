//! fence against real boxes: bubblewrap, the kernel's namespaces, Landlock
//! and seccomp of the machine the tests run on. Each test makes its own
//! home directory and work tree below Cargo's temporary directory and runs
//! the fence binary with them. Without bubblewrap or user namespaces the
//! tests say so and pass over the box.
//!
//! Linux only: the box is.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Lab {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    work: PathBuf,
}

impl Lab {
    fn new() -> Lab {
        let dir = tempfile::Builder::new()
            .prefix("box-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let work = root.join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(home.join("secret.txt"), "hidden").unwrap();
        Lab {
            _dir: dir,
            root,
            home,
            work,
        }
    }

    fn command(&self, args: &[&str], cmd: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fence"));
        c.arg("run")
            .args(args)
            .arg("--box")
            .arg(self.root.join("box"))
            .arg("--")
            .args(cmd)
            .current_dir(&self.work)
            .env("HOME", &self.home)
            .env_remove("KM_HOME")
            .env_remove("KM_SESSION_ID")
            .env_remove("KM_CONFIG_PATH")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str], cmd: &[&str]) -> Output {
        self.command(args, cmd).output().unwrap()
    }

    fn sh(&self, args: &[&str], script: &str) -> Output {
        self.run(args, &["sh", "-c", script])
    }

    fn policy(&self, name: &str, text: &str) -> String {
        let p = self.root.join(name);
        std::fs::write(&p, text).unwrap();
        p.to_string_lossy().into_owned()
    }
}

fn can_box() -> bool {
    let ok = Command::new("bwrap")
        .args([
            "--unshare-user",
            "--unshare-net",
            "--ro-bind",
            "/",
            "/",
            "--",
            "true",
        ])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("bubblewrap cannot build a box here; the test passes over it");
    }
    ok
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// An HTTP server on the machine's loopback that answers every request
/// with `ok`.
fn server() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut c in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match c.read(&mut b) {
                        Ok(1) => head.push(b[0]),
                        _ => return,
                    }
                }
                let _ = c.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            });
        }
    });
    port
}

#[test]
fn writes_go_to_the_work_tree_only() {
    if !can_box() {
        return;
    }
    let lab = Lab::new();
    let out = lab.sh(
        &[],
        r#"echo hi > out.txt; ls -A "$HOME" | wc -l; touch "$HOME/x" 2>&1;
           touch /usr/fence-test 2>&1; echo t > /tmp/t && cat /tmp/t;
           echo n > /dev/null && echo dev-ok > /dev/stdout"#,
    );
    let so = text(&out.stdout);
    assert!(out.status.success(), "{so}\n{}", text(&out.stderr));
    assert_eq!(
        std::fs::read_to_string(lab.work.join("out.txt")).unwrap(),
        "hi\n"
    );
    let lines: Vec<&str> = so.lines().collect();
    assert_eq!(lines[0].trim(), "0", "the home directory is empty: {so}");
    assert!(so.contains("Read-only file system"), "{so}");
    assert!(so.contains("\nt\n") && so.contains("dev-ok"), "{so}");
    assert!(!lab.home.join("x").exists());
}

#[test]
fn read_and_hide() {
    if !can_box() {
        return;
    }
    let lab = Lab::new();
    let tool = lab.home.join(".tool");
    std::fs::create_dir_all(&tool).unwrap();
    std::fs::write(tool.join("conf"), "conf-ok").unwrap();
    std::fs::write(tool.join("token"), "do-not-show").unwrap();
    let out = lab.sh(
        &["--read", "~/.tool", "--hide", "~/.tool/token"],
        r#"cat "$HOME/.tool/conf"; echo; cat "$HOME/.tool/token"; echo "[end]"; cat "$HOME/secret.txt" 2>&1 || true"#,
    );
    let so = text(&out.stdout);
    assert!(so.starts_with("conf-ok\n[end]"), "{so}");
    assert!(
        !so.contains("do-not-show") && !so.contains("hidden"),
        "{so}"
    );
}

#[test]
fn environment_is_filtered() {
    if !can_box() {
        return;
    }
    let lab = Lab::new();
    let out = lab
        .command(&[], &["sh", "-c", "env | cut -d= -f1 | sort"])
        .env("SOME_SERVICE_TOKEN", "x")
        .output()
        .unwrap();
    let so = text(&out.stdout);
    assert!(!so.contains("SOME_SERVICE_TOKEN"), "{so}");
    assert!(so.contains("HTTPS_PROXY") && so.contains("PATH"), "{so}");
}

#[test]
fn network_only_through_the_proxy() {
    if !can_box() {
        return;
    }
    let lab = Lab::new();
    let (allowed, other) = (server(), server());
    let rule = format!("127.0.0.1:{allowed}");
    let script = format!(
        r#"curl -s -m 5 --noproxy '*' http://127.0.0.1:{allowed}/ >/dev/null && echo direct-reached || echo direct-blocked
           curl -s -m 5 --noproxy '' -x "$HTTP_PROXY" http://127.0.0.1:{allowed}/; echo
           curl -s -m 5 -p --noproxy '' -x "$HTTPS_PROXY" http://127.0.0.1:{allowed}/; echo
           curl -s -m 5 -o /dev/null -w '%{{http_code}}' --noproxy '' -x "$HTTP_PROXY" http://127.0.0.1:{other}/; echo"#
    );
    let ledger = lab.root.join("ledger.jsonl");
    let out = lab.sh(
        &["--net", &rule, "--ledger", ledger.to_str().unwrap()],
        &script,
    );
    let so = text(&out.stdout);
    let se = text(&out.stderr);
    let lines: Vec<&str> = so.lines().collect();
    assert_eq!(lines, ["direct-blocked", "ok", "ok", "403"], "{so}\n{se}");
    assert!(se.contains(&format!("refused 127.0.0.1:{other}")), "{se}");
    let ledger = std::fs::read_to_string(ledger).unwrap();
    assert_eq!(
        ledger.matches("\"decision\":\"allow\"").count(),
        2,
        "{ledger}"
    );
    assert_eq!(
        ledger.matches("\"decision\":\"deny\"").count(),
        1,
        "{ledger}"
    );
    assert!(ledger.contains("\"kind\":\"run\""), "{ledger}");
}

#[test]
fn loopback_ports_reach_the_machine() {
    if !can_box() {
        return;
    }
    let lab = Lab::new();
    let port = server();
    let out = lab.sh(
        &["--loopback", &port.to_string()],
        &format!("curl -s -m 5 --noproxy '*' http://127.0.0.1:{port}/"),
    );
    assert_eq!(text(&out.stdout), "ok", "{}", text(&out.stderr));
}

#[test]
fn syscall_filter() {
    if !can_box() {
        return;
    }
    let lab = Lab::new();
    let out = lab.sh(&[], "unshare -U true 2>&1; echo status=$?");
    let so = text(&out.stdout);
    assert!(
        so.contains("Operation not permitted") && so.contains("status=1"),
        "{so}"
    );
    let policy = lab.policy("ns.toml", "[syscalls]\nallow = [\"namespaces\"]\n");
    let out = lab.sh(&["--policy", &policy], "unshare -U true; echo status=$?");
    assert!(
        text(&out.stdout).contains("status=0"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn sockets_are_hidden() {
    use std::os::fd::AsRawFd;

    if !can_box() {
        return;
    }
    let lab = Lab::new();
    let dir = lab.root.join("run");
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("daemon.sock");
    // Bind through /proc/self/fd/<dir_fd>/daemon.sock so deep checkout paths
    // never exceed UNIX_PATH_MAX (SUN_LEN = 108 bytes).
    let dir_fd = std::fs::File::open(&dir).unwrap();
    let bind_path = format!("/proc/self/fd/{}/daemon.sock", dir_fd.as_raw_fd());
    let _l = std::os::unix::net::UnixListener::bind(&bind_path).unwrap();
    assert!(sock.exists(), "socket should exist at {}", sock.display());
    let policy = lab.policy(
        "sock.toml",
        &format!("[box]\nhide_sockets = [\"{}\"]\n", dir.display()),
    );
    let check = format!(
        "test -S {0} && echo socket || echo no-socket; test -e {0} && echo exists",
        sock.display()
    );
    let out = lab.sh(&[], &check);
    assert_eq!(text(&out.stdout), "socket\nexists\n");
    let out = lab.sh(&["--policy", &policy], &check);
    assert_eq!(text(&out.stdout), "no-socket\nexists\n");
}

#[test]
fn exit_status_and_signals() {
    if !can_box() {
        return;
    }
    let lab = Lab::new();
    assert_eq!(lab.sh(&[], "exit 7").status.code(), Some(7));
    assert_eq!(lab.sh(&[], "kill -TERM $$").status.code(), Some(143));
    assert_eq!(
        lab.run(&[], &["no-such-command-xyz"]).status.code(),
        Some(126)
    );
}

#[test]
fn a_bad_policy_runs_nothing() {
    let lab = Lab::new();
    let policy = lab.policy("bad.toml", "[files]\nreed = [\"~\"]\n");
    let out = lab.run(&["--policy", &policy], &["touch", "ran"]);
    assert_eq!(out.status.code(), Some(126));
    assert!(text(&out.stderr).contains("reed"), "{}", text(&out.stderr));
    assert!(!lab.work.join("ran").exists());
    let out = lab.run(&["--net", "no-port"], &["touch", "ran"]);
    assert_eq!(out.status.code(), Some(126));
    assert!(!lab.work.join("ran").exists());
}

#[test]
fn dry_run_shows_the_box() {
    if Command::new("bwrap").arg("--version").output().is_err() {
        return;
    }
    let lab = Lab::new();
    let out = lab.run(&["--dry-run", "--net", "api.anthropic.com:443"], &["true"]);
    let so = text(&out.stdout);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        so.contains("# bubblewrap") && so.contains("--unshare-net"),
        "{so}"
    );
    assert!(so.contains("\"api.anthropic.com:443\""), "{so}");
    assert!(!lab.root.join("box").exists(), "a dry run creates nothing");
}

#[test]
fn verbose_says_how_the_box_holds() {
    if !can_box() {
        return;
    }
    let lab = Lab::new();
    let out = lab.run(&["-v"], &["true"]);
    let se = text(&out.stderr);
    assert!(
        se.contains("fence: boxed") && se.contains("no network"),
        "{se}"
    );
    assert!(se.contains("syscall filter on"), "{se}");
    assert!(!se.contains("landlock none"), "{se}");
}

fn km_lab() -> (Lab, PathBuf) {
    let lab = Lab::new();
    let km = lab.root.join("km");
    for d in ["bin", "config/fence.d", "sessions", "var"] {
        std::fs::create_dir_all(km.join(d)).unwrap();
    }
    std::fs::write(km.join("sessions/s1.session"), "{}\n").unwrap();
    (lab, km)
}

#[test]
fn under_kernel_mesh() {
    if !can_box() {
        return;
    }
    let (lab, km) = km_lab();
    let port = server();
    std::fs::write(
        km.join("config/fence.d/50-test.toml"),
        format!("[net]\nallow = [\"127.0.0.1:{port}\"]\n[env]\nset = {{ MARKER = \"$BOX/m\" }}\n"),
    )
    .unwrap();
    let tool = lab.home.join(".tool");
    std::fs::create_dir_all(&tool).unwrap();
    std::fs::write(tool.join("conf"), "conf-ok").unwrap();
    let script = format!(
        r#"cat "$HOME/.tool/conf"; echo; echo "marker=$MARKER"; ls "$KM_HOME/sessions" 2>&1 | head -1;
           curl -s -m 5 --noproxy '' -x "$HTTP_PROXY" http://127.0.0.1:{port}/; echo"#
    );
    let mut c = Command::new(env!("CARGO_BIN_EXE_fence"));
    let out = c
        .args(["run", "--km", "--", "sh", "-c", &script])
        .current_dir(&lab.work)
        .env("HOME", &lab.home)
        .env("KM_HOME", &km)
        .env("KM_SESSION_ID", "s1")
        .env_remove("KM_CONFIG_PATH")
        .env("KM_X_FENCE_READ", "~/.tool")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let so = text(&out.stdout);
    let lines: Vec<&str> = so.lines().collect();
    assert!(out.status.success(), "{so}\n{}", text(&out.stderr));
    let start: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(start["type"], "x-fence.start");
    assert_eq!(start["net_allow"][0], format!("127.0.0.1:{port}"));
    assert_eq!(lines[1], "conf-ok");
    let box_dir = km.canonicalize().unwrap().join("var/fence/s1");
    assert_eq!(lines[2], format!("marker={}/m", box_dir.display()));
    assert!(!lines[3].contains("s1.session"), "{so}");
    assert_eq!(lines[4], "ok");
    let end: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(end["type"], "x-fence.end");
    assert_eq!(end["allowed"], 1);
    let sidecar = std::fs::read_to_string(km.join("sessions/s1.x-fence.jsonl")).unwrap();
    assert!(sidecar.contains("\"session\":\"s1\""), "{sidecar}");
    assert!(box_dir.join("policy.toml").is_file());
}

#[test]
fn learn_mode_proposes() {
    if !can_box() || Command::new("strace").arg("-V").output().is_err() {
        return;
    }
    let lab = Lab::new();
    std::fs::write(lab.home.join(".gitconfig"), "[user]\n").unwrap();
    let port = server();
    let ledger = lab.root.join("learn.jsonl");
    let out = lab.sh(
        &["--learn", "--ledger", ledger.to_str().unwrap()],
        &format!(
            r#"cat "$HOME/.gitconfig" 2>/dev/null; curl -s -m 5 --noproxy '' -x "$HTTP_PROXY" http://127.0.0.1:{port}/"#
        ),
    );
    let so = text(&out.stdout);
    let se = text(&out.stderr);
    assert_eq!(so, "ok", "learn mode lets hosts through: {se}");
    assert!(se.contains("\"~/.gitconfig\""), "{se}");
    assert!(se.contains(&format!("\"127.0.0.1:{port}\"")), "{se}");
    let proposal = std::fs::read_to_string(lab.root.join("box/proposal.toml")).unwrap();
    assert!(proposal.contains("~/.gitconfig"));
    let again = Command::new(env!("CARGO_BIN_EXE_fence"))
        .args(["propose", ledger.to_str().unwrap()])
        .env("HOME", &lab.home)
        .output()
        .unwrap();
    let text = text(&again.stdout);
    assert!(text.contains("\"~/.gitconfig\""), "{text}");
    assert!(text.contains(&format!("\"127.0.0.1:{port}\"")), "{text}");
    assert!(!Path::new(&lab.home.join("never")).exists());
}
