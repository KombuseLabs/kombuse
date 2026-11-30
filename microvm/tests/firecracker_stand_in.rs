//! A run with a stand-in for Firecracker: what a run does on the host
//! around the VM, without `/dev/kvm` and without the downloads. Needs
//! e2fsprogs, as every run does.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use microvm::backend::{Prepared, prepare};
use microvm::firecracker::{Firecracker, Launch};
use microvm::result::Outcome;
use microvm::spec::{Machine, Root, Spec};
use microvm::{Artifact, RunResult, hash};

fn pinned(dir: &Path, name: &str, bytes: &[u8]) -> Artifact {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    Artifact {
        path,
        version: None,
        sha256: hash::sha256_bytes(bytes),
    }
}

/// A backend whose Firecracker is the shell script `script`, run in the
/// run directory; the kernel and the initramfs are files nothing reads.
fn stand_in(dir: &Path, script: &str) -> Firecracker {
    let firecracker = pinned(
        dir,
        "firecracker",
        format!("#!/bin/sh\n{script}").as_bytes(),
    );
    std::fs::set_permissions(&firecracker.path, std::fs::Permissions::from_mode(0o755)).unwrap();
    Firecracker::new(Launch {
        firecracker,
        kernel: pinned(dir, "vmlinux", b"no kernel"),
        initramfs: pinned(dir, "initramfs.cpio", b"no initramfs"),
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

async fn run(backend: &Firecracker, spec: Spec, dir: &Path) -> RunResult {
    prepare(backend, spec, dir)
        .await
        .unwrap()
        .run(std::future::pending())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_vm_that_ends_without_a_status_failed_the_guest_and_has_no_exit_status() {
    let (_temp, dir) = tempdir();
    let backend = stand_in(&dir, "test -f vm.json && test -f job.ext4\n");
    let r = run(&backend, spec(&dir), &dir.join("run")).await;
    assert_eq!(r.outcome, Outcome::GuestFailed, "{r:?}");
    assert_eq!((r.exit_code, r.signal), (None, None));
    assert!(r.wall_ms.is_some());
    assert_eq!(RunResult::read(&dir.join("run")).unwrap(), r);
    for pin in ["firecracker", "kernel", "initramfs", "image"] {
        assert!(r.pins.contains_key(pin), "{pin}");
    }
}

#[tokio::test]
async fn a_firecracker_that_fails_without_a_status_failed_the_launch_and_says_why() {
    let (_temp, dir) = tempdir();
    let backend = stand_in(&dir, "echo '[x:main] Error: no /dev/kvm' >&2\nexit 1\n");
    let r = run(&backend, spec(&dir), &dir.join("run")).await;
    assert_eq!(r.outcome, Outcome::LaunchFailed, "{r:?}");
    assert!(r.reason.unwrap().contains("Error: no /dev/kvm"));
    assert_eq!(r.stdout, None);
}

#[tokio::test]
async fn a_cancelled_run_kills_firecracker_and_says_so() {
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
    assert_eq!(r.exit_code, None);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn an_image_that_is_not_the_pinned_one_is_refused_before_the_drives_are_made() {
    let (_temp, dir) = tempdir();
    let backend = stand_in(&dir, "exit 0\n");
    let mut s = spec(&dir);
    if let Root::Image { image, .. } = &mut s.root {
        image.sha256 = "0".repeat(64);
    }
    let err = prepare(&backend, s, &dir.join("run")).await.err().unwrap();
    assert!(matches!(err, microvm::Error::Checksum { .. }), "{err}");
    assert!(!dir.join("run/job.ext4").exists());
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
    let script = "test -f vm.json && test -f job.ext4\n";
    let before = run(&stand_in(&dir, script), spec(&dir), &dir.join("before")).await;
    let backend = stand_in(&dir, script).with_verify_while_booting();
    let r = run(&backend, spec(&dir), &dir.join("run")).await;
    assert_eq!(r.outcome, Outcome::GuestFailed, "{r:?}");
    assert_eq!((r.outcome, &r.pins), (before.outcome, &before.pins));
}

#[tokio::test]
async fn hashed_while_booting_a_missing_image_is_refused_before_the_drives_are_made() {
    let (_temp, dir) = tempdir();
    let backend = stand_in(&dir, "exit 0\n").with_verify_while_booting();
    let s = spec(&dir);
    if let Root::Image { image, .. } = &s.root {
        std::fs::remove_file(&image.path).unwrap();
    }
    let err = prepare(&backend, s, &dir.join("run")).await.err().unwrap();
    assert!(matches!(err, microvm::Error::Io { .. }), "{err}");
    assert!(!dir.join("run/job.ext4").exists());
}

#[tokio::test]
async fn a_root_of_files_is_not_what_firecracker_boots() {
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
    assert!(matches!(err, microvm::Error::Unsupported { .. }), "{err}");
    assert!(!dir.join("run").exists());
}
