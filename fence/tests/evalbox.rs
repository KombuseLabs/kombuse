//! kernel-mesh's evalbox (`kernel-mesh/contrib/evalbox/50-evalbox`) is a
//! `wrap.d` entry that runs fence; this checks the contract its README
//! states, with a shell script in place of the adapter.
//!
//! Linux only: the box is.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../kernel-mesh/contrib/evalbox/50-evalbox")
}

fn has_evalbox(path: &Path) -> bool {
    if !path.is_file() {
        eprintln!(
            "evalbox script {} is not present in this checkout; skipping",
            path.display()
        );
        return false;
    }
    true
}

fn can_box() -> bool {
    Command::new("bwrap")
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
        .is_ok_and(|s| s.success())
}

struct Km {
    _dir: tempfile::TempDir,
    home: PathBuf,
    km: PathBuf,
    work: PathBuf,
}

fn km() -> Km {
    let dir = tempfile::Builder::new()
        .prefix("evalbox-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (home, km, work) = (root.join("home"), root.join("km"), root.join("work"));
    for d in [
        home.join(".tool"),
        km.join("config"),
        km.join("sessions"),
        work.clone(),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(home.join(".tool/conf"), "conf-ok").unwrap();
    std::fs::write(home.join(".claude.json"), "{\"owner\":true}").unwrap();
    Km {
        _dir: dir,
        home,
        km,
        work,
    }
}

fn run(k: &Km, eval: bool, script_text: &str) -> Output {
    let bin = Path::new(env!("CARGO_BIN_EXE_fence")).parent().unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let mut c = Command::new(script());
    c.args(["sh", "-c", script_text])
        .current_dir(&k.work)
        .env("PATH", path)
        .env("HOME", &k.home)
        .env("KM_HOME", &k.km)
        .env("KM_SESSION_ID", "s1")
        .env("KM_X_EVALBOX_ALLOW", "~/.tool")
        .env("CLAUDECODE", "1")
        .env("ANTHROPIC_API_KEY", "sk-test")
        .env_remove("KM_CONFIG_PATH")
        .stdin(Stdio::null());
    if eval {
        c.env("KM_EVAL", "e1");
    } else {
        c.env_remove("KM_EVAL");
    }
    c.output().unwrap()
}

#[test]
fn boxes_eval_runs() {
    if !has_evalbox(&script()) {
        return;
    }
    if !can_box() {
        eprintln!("bubblewrap cannot build a box here; the test passes over it");
        return;
    }
    let k = km();
    let out = run(
        &k,
        true,
        r#"echo "config=$CLAUDE_CONFIG_DIR"; touch "$CLAUDE_CONFIG_DIR/state" && echo wrote;
           cat "$HOME/.tool/conf"; echo; cat "$HOME/.claude.json" 2>/dev/null || echo no-owner-config;
           echo "claudecode=${CLAUDECODE:-unset} key=${ANTHROPIC_API_KEY:-unset}";
           git var GIT_AUTHOR_IDENT | cut -d'>' -f1;
           curl -s -m 5 -o /dev/null -w '%{http_code}\n' https://example.com/; exit 0"#,
    );
    let so = String::from_utf8_lossy(&out.stdout);
    let se = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{so}\n{se}");
    let lines: Vec<&str> = so.lines().collect();
    let config = k.km.join("var/evalbox/s1/claude");
    let start: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(start["type"], "x-evalbox.start");
    assert_eq!(start["config_dir"], config.to_str().unwrap());
    let fence: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(fence["type"], "x-fence.start");
    assert_eq!(fence["net_allow"][0], "api.anthropic.com:443");
    assert_eq!(lines[2], format!("config={}", config.display()));
    assert_eq!(lines[3], "wrote");
    assert!(config.join("state").is_file());
    assert_eq!(lines[4], "conf-ok");
    assert_eq!(lines[5], "no-owner-config");
    assert_eq!(lines[6], "claudecode=unset key=sk-test");
    assert_eq!(lines[7], "km-eval <km-eval@localhost");
    assert_eq!(lines[8], "000");
    assert!(se.contains("refused example.com:443"), "{se}");
    let end: serde_json::Value = serde_json::from_str(lines[9]).unwrap();
    assert_eq!(end["type"], "x-fence.end");
    assert!(k.km.join("sessions/s1.x-fence.jsonl").is_file());
    assert!(k.km.join("var/evalbox/s1/policy.toml").is_file());
}

#[test]
fn other_runs_pass_through() {
    if !has_evalbox(&script()) {
        return;
    }
    let k = km();
    let out = run(&k, false, "echo plain; cat \"$HOME/.claude.json\"");
    let so = String::from_utf8_lossy(&out.stdout);
    assert_eq!(so, "plain\n{\"owner\":true}");
}

/// A stand-in for prxy in `dir`: it writes the options it was given, one a
/// line, to `dir/options`, and sets what `prxy run` sets for the command
/// after `--`, with `port` as its port.
fn stand_in_prxy(dir: &Path, port: u16) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let fake = dir.join("prxy");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\n[ \"$1\" = run ] && shift\n: >\"{options}\"\n\
             while [ $# -gt 0 ] && [ \"$1\" != -- ]; do printf '%s\\n' \"$1\" >>\"{options}\"; shift; done\n\
             shift\n\
             PRXY_URL=http://127.0.0.1:{port} ANTHROPIC_BASE_URL=http://127.0.0.1:{port} \
             ANTHROPIC_API_KEY=prxy-placeholder exec \"$@\"\n",
            options = dir.join("options").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    dir.to_path_buf()
}

/// `40-prxy` hands prxy the run's budget when the headers give it in
/// dollars with all four prices, and nothing otherwise. No box is needed:
/// the chain after it is a plain command.
#[test]
fn prxy_entry_hands_prxy_the_budget_of_the_run() {
    let entry = script().with_file_name("40-prxy");
    if !has_evalbox(&entry) {
        return;
    }
    let k = km();
    let stand_in = stand_in_prxy(&k.work.parent().unwrap().join("stand-in-budget"), 9);
    let path = format!("{}:{}", stand_in.display(), std::env::var("PATH").unwrap());
    let options = |env: &[(&str, &str)]| -> String {
        let mut c = Command::new(&entry);
        c.args(["sh", "-c", "echo \"loopback=$KM_X_FENCE_LOOPBACK\""])
            .env("PATH", &path)
            .env("KM_EVAL", "e1")
            .env_remove("KM_X_FENCE_LOOPBACK")
            .stdin(Stdio::null());
        for name in [
            "KM_MAX_BUDGET_USD",
            "KM_PRICE_INPUT",
            "KM_PRICE_OUTPUT",
            "KM_PRICE_CACHE_READ",
            "KM_PRICE_CACHE_WRITE",
        ] {
            c.env_remove(name);
        }
        c.envs(env.iter().copied());
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "loopback=9\n");
        std::fs::read_to_string(stand_in.join("options")).unwrap()
    };
    let all = [
        ("KM_MAX_BUDGET_USD", "0.5"),
        ("KM_PRICE_INPUT", "0.10"),
        ("KM_PRICE_OUTPUT", "0.50"),
        ("KM_PRICE_CACHE_READ", "0.01"),
        ("KM_PRICE_CACHE_WRITE", "0.125"),
    ];
    assert_eq!(
        options(&all),
        "--max-usd\n0.5\n--price\ninput=0.10,output=0.50,cache-read=0.01,cache-write=0.125\n"
    );
    assert_eq!(options(&[]), "", "no budget without the headers");
    assert_eq!(
        options(&all[..4]),
        "",
        "no budget in dollars without every price"
    );
}

/// `40-prxy` before `50-evalbox`, with a stand-in for prxy that sets what
/// `prxy run` sets: the box reaches the stand-in's port on its own
/// loopback, and the agent holds the placeholder, not the key.
#[test]
fn prxy_entry_hands_the_box_its_port() {
    use std::io::{Read, Write};
    let entry = script().with_file_name("40-prxy");
    if !has_evalbox(&script()) || !has_evalbox(&entry) {
        return;
    }
    if !can_box() {
        eprintln!("bubblewrap cannot build a box here; the test passes over it");
        return;
    }
    let k = km();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut c in listener.incoming().flatten() {
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match c.read(&mut b) {
                    Ok(1) => head.push(b[0]),
                    _ => break,
                }
            }
            let _ = c.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nprxy-1",
            );
        }
    });
    let stand_in = stand_in_prxy(&k.work.parent().unwrap().join("stand-in"), port);

    let bin = Path::new(env!("CARGO_BIN_EXE_fence")).parent().unwrap();
    let path = format!(
        "{}:{}:{}",
        stand_in.display(),
        bin.display(),
        std::env::var("PATH").unwrap()
    );
    let entry = script().with_file_name("40-prxy");
    let out = Command::new(&entry)
        .arg(script())
        .args([
            "sh",
            "-c",
            r#"echo "key=$ANTHROPIC_API_KEY loopback=$KM_X_FENCE_LOOPBACK"; curl -s -m 5 --noproxy '*' "$ANTHROPIC_BASE_URL/v1/messages"; echo"#,
        ])
        .current_dir(&k.work)
        .env("PATH", path)
        .env("HOME", &k.home)
        .env("KM_HOME", &k.km)
        .env("KM_SESSION_ID", "s2")
        .env("KM_EVAL", "e1")
        .env("ANTHROPIC_API_KEY", "sk-real")
        .env_remove("KM_CONFIG_PATH")
        .env_remove("KM_X_FENCE_LOOPBACK")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let so = String::from_utf8_lossy(&out.stdout);
    let se = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{so}\n{se}");
    let lines: Vec<&str> = so.lines().collect();
    let fence: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(fence["loopback"][0], port);
    assert_eq!(lines[2], format!("key=prxy-placeholder loopback={port}"));
    assert_eq!(lines[3], "prxy-1");
    let ledger = std::fs::read_to_string(k.km.join("sessions/s2.x-fence.jsonl")).unwrap();
    assert!(ledger.contains("\"via\":\"loopback\""), "{ledger}");
}
