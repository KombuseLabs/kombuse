//! What the worker refuses before it loads anything: no KVM, no library.

use std::path::Path;
use std::process::{Command, Stdio};

use microvm_krun_worker::Artifact;
use microvm_krun_worker::{Config, FORMAT, KernelFormat, Limits, exit};

fn worker() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_microvm-krun-worker"));
    command
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn config(dir: &Path, supervisor_pid: u32) -> std::path::PathBuf {
    let pin = |name: &str| Artifact {
        path: dir.join(name),
        version: None,
        sha256: "0".repeat(64),
    };
    let config = Config {
        format: FORMAT.into(),
        library: pin("libkrun.so"),
        kernel: pin("vmlinux"),
        kernel_format: KernelFormat::Elf,
        initramfs: pin("initramfs.cpio"),
        cmdline: "console=ttyS0".into(),
        cpus: 1,
        memory_mib: 256,
        console: dir.join("console.log"),
        disks: vec![],
        ports: vec![],
        features: vec![],
        supervisor_pid,
        limits: Limits {
            file_bytes: 1 << 20,
            address_space_bytes: 1 << 31,
            cpu_seconds: 10,
            descriptors: 64,
        },
        confine: None,
    };
    let path = dir.join("worker.json");
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    path
}

#[test]
fn an_environment_or_a_missing_configuration_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path(), std::process::id());
    let status = worker().arg(&path).env("HOME", "/").status().unwrap();
    assert_eq!(status.code(), Some(exit::SETUP));
    let status = worker()
        .arg(dir.path().join("missing.json"))
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(exit::SETUP));
    let status = worker().status().unwrap();
    assert_eq!(status.code(), Some(exit::SETUP));
}

#[test]
fn another_parent_than_the_supervisor_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path(), 1);
    assert_eq!(
        worker().arg(&path).status().unwrap().code(),
        Some(exit::ORPHANED)
    );
}

#[test]
fn files_that_are_not_the_pinned_ones_are_refused_before_loading() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["libkrun.so", "vmlinux", "initramfs.cpio"] {
        std::fs::write(dir.path().join(name), b"not the pinned bytes").unwrap();
    }
    let path = config(dir.path(), std::process::id());
    assert_eq!(
        worker().arg(&path).status().unwrap().code(),
        Some(exit::SETUP)
    );
    assert!(!dir.path().join("console.log").exists());
}
