//! A run with a stand-in for the worker: what the backend does on the host
//! around the VM, without `/dev/kvm` and without libkrun. Needs e2fsprogs.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use microvm::backend::{Prepared, prepare};
use microvm::libkrun::{Launch, Libkrun};
use microvm::result::Outcome;
use microvm::spec::{Machine, Port, PortTarget, Root, Spec};
use microvm::{Artifact, Error, RunResult, hash};

fn pinned(dir: &Path, name: &str, bytes: &[u8]) -> Artifact {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    Artifact {
        path,
        version: None,
        sha256: hash::sha256_bytes(bytes),
    }
}

/// The first bytes of a kernel for this host, all the backend reads of it:
/// an x86-64 ELF header, or an arm64 Image's magic.
fn kernel_header() -> Vec<u8> {
    let mut h = vec![0u8; 64];
    if cfg!(target_arch = "aarch64") {
        h[56..60].copy_from_slice(b"ARM\x64");
    } else {
        h[..6].copy_from_slice(b"\x7fELF\x02\x01");
        h[18..20].copy_from_slice(&62u16.to_le_bytes());
    }
    h
}

/// A backend whose worker is the shell script `script`, run in the run
/// directory with `worker.json` as its argument.
fn stand_in(dir: &Path, script: &str) -> Libkrun {
    let worker = pinned(dir, "worker", format!("#!/bin/sh\n{script}").as_bytes());
    std::fs::set_permissions(&worker.path, std::fs::Permissions::from_mode(0o755)).unwrap();
    Libkrun::new(Launch {
        library: pinned(dir, "libkrun.so", b"no library"),
        kernel: pinned(dir, "vmlinux", &kernel_header()),
        initramfs: pinned(dir, "initramfs.cpio", b"no initramfs"),
        worker,
    })
}

fn spec(dir: &Path) -> Spec {
    Spec::new(
        Machine {
            cpus: 1,
            memory_mib: 256,
        },
        Root::Image {
            image: pinned(dir, "image.sqfs", b"not read"),
            layers: vec![],
            keep_upper: None,
        },
        vec!["true".into()],
        "/job/tree",
        10_000,
    )
}

fn tempdir() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(temp.path()).unwrap();
    (temp, path)
}

async fn run(backend: &Libkrun, spec: Spec, dir: &Path) -> RunResult {
    prepare(backend, spec, dir)
        .await
        .unwrap()
        .run(std::future::pending())
        .await
        .unwrap()
}

#[tokio::test]
async fn the_worker_gets_its_configuration_and_a_failure_says_why() {
    let (_temp, dir) = tempdir();
    let backend = stand_in(
        &dir,
        "test -f \"$1\" && test -f job.ext4 && test -f denied-canary || exit 3\necho 'missing API: krun_add_disk' >&2\nexit 120\n",
    );
    let r = run(&backend, spec(&dir), &dir.join("run")).await;
    assert_eq!(r.outcome, Outcome::LaunchFailed, "{r:?}");
    let reason = r.reason.unwrap();
    assert!(
        reason.contains("120") && reason.contains("krun_add_disk"),
        "{reason}"
    );
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("run/worker.json")).unwrap()).unwrap();
    let disks: Vec<_> = config["disks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(disks, ["image", "job"]);
    assert!(
        config["confine"]["write"][0]
            .as_str()
            .unwrap()
            .ends_with("job.ext4")
    );
    assert_eq!(
        RunResult::read(&dir.join("run")).unwrap().outcome,
        Outcome::LaunchFailed
    );
}

#[tokio::test]
async fn a_worker_that_ends_cleanly_without_a_status_failed_the_guest() {
    let (_temp, dir) = tempdir();
    let backend = stand_in(&dir, "exit 0\n");
    let r = run(&backend, spec(&dir), &dir.join("run")).await;
    assert_eq!(r.outcome, Outcome::GuestFailed, "{r:?}");
    assert_eq!(r.exit_code, None);
}

#[tokio::test]
async fn a_cancelled_run_kills_the_worker() {
    let (_temp, dir) = tempdir();
    let backend = stand_in(&dir, "exec sleep 60\n");
    let prepared = prepare(&backend, spec(&dir), &dir.join("run"))
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let r = prepared
        .run(tokio::time::sleep(Duration::from_millis(200)))
        .await
        .unwrap();
    assert_eq!(r.outcome, Outcome::Cancelled, "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn a_port_gives_the_worker_its_console_port_on_descriptor_3() {
    let (_temp, dir) = tempdir();
    // The stand-in says whether descriptor 3 is a socket, then ends.
    let backend = stand_in(&dir, "test -S /dev/fd/3 && echo socket: > fd3\nexit 0\n");
    let mut s = spec(&dir);
    s.ways_out.ports.push(Port {
        guest: 8080,
        to: PortTarget::Tcp("127.0.0.1:1".into()),
    });
    let r = run(&backend, s, &dir.join("run")).await;
    assert_eq!(r.outcome, Outcome::GuestFailed, "{r:?}");
    let fd3 = std::fs::read_to_string(dir.join("run/fd3")).unwrap();
    assert!(fd3.starts_with("socket:"), "{fd3}");
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("run/worker.json")).unwrap()).unwrap();
    assert_eq!(config["ports"][0]["name"], "microvm-ports");
    assert_eq!(config["ports"][0]["fd"], 3);
}

#[tokio::test]
async fn a_root_of_files_is_not_offered_yet_and_nothing_is_made() {
    let (_temp, dir) = tempdir();
    let backend = stand_in(&dir, "exit 0\n");
    let mut s = spec(&dir);
    s.root = Root::Files {
        files: vec![microvm::spec::GuestFile {
            guest_path: "/probe".into(),
            artifact: pinned(&dir, "probe", b"x"),
        }],
    };
    let err = prepare(&backend, s, &dir.join("run")).await.err().unwrap();
    assert!(matches!(err, Error::Unsupported { .. }), "{err}");
    assert!(!dir.join("run").exists());
}

#[tokio::test]
async fn hashed_while_booting_an_image_that_is_not_the_pinned_one_kills_the_vm_and_publishes_nothing()
 {
    let (_temp, dir) = tempdir();
    let backend = stand_in(&dir, "exec sleep 60\n").with_verify_while_booting();
    let mut s = spec(&dir);
    if let Root::Image { image, .. } = &mut s.root {
        image.sha256 = "0".repeat(64);
    }
    let started = std::time::Instant::now();
    let r = run(&backend, s, &dir.join("run")).await;
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the VM was not killed"
    );
    assert_eq!(r.outcome, Outcome::LaunchFailed, "{r:?}");
    assert!(
        r.reason.as_deref().unwrap().contains("not the pinned"),
        "{r:?}"
    );
    assert_eq!((r.exit_code, &r.stdout, &r.stderr), (None, &None, &None));
    assert_eq!(RunResult::read(&dir.join("run")).unwrap(), r);
}

#[tokio::test]
async fn hashed_while_booting_a_pinned_image_runs_as_when_hashed_before() {
    let (_temp, dir) = tempdir();
    let script = "exit 0\n";
    let before = run(&stand_in(&dir, script), spec(&dir), &dir.join("before")).await;
    let backend = stand_in(&dir, script).with_verify_while_booting();
    let r = run(&backend, spec(&dir), &dir.join("run")).await;
    assert_eq!(r.outcome, Outcome::GuestFailed, "{r:?}");
    assert_eq!((r.outcome, &r.pins), (before.outcome, &before.pins));
}

#[tokio::test]
async fn failed_egress_open_does_not_remove_preexisting_egress_socket_file() {
    let (_temp, dir) = tempdir();
    let run_dir = dir.join("run");
    let backend = stand_in(&dir, "exit 0\n");
    let mut s = spec(&dir);
    s.ways_out.egress = Some(microvm::spec::Egress {
        allow: vec!["example.com:443".into()],
        learn: false,
    });
    let prepared = prepare(&backend, s, &run_dir).await.unwrap();
    // Pre-place an egress.sock file that open_egress refuses to take over.
    let sentinel = run_dir.join("egress.sock");
    std::fs::write(&sentinel, b"do-not-delete").unwrap();
    let r = prepared.run(std::future::pending()).await.unwrap();
    assert_eq!(r.outcome, Outcome::LaunchFailed, "{r:?}");
    assert!(
        sentinel.exists(),
        "run_control removed a pre-existing egress.sock it did not open"
    );
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"do-not-delete");
}
