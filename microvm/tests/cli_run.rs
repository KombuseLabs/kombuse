//! `microvm run` without KVM: the backend is named and never replaced, a
//! setup without its section and a spec the backend cannot run are
//! refused with status 125 and nothing made.

use std::path::Path;
use std::process::Command;

fn microvm() -> Command {
    Command::new(env!("CARGO_BIN_EXE_microvm"))
}

fn write(dir: &Path, name: &str, text: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

const SPEC: &str = r#"{"format":"microvm-spec/1","machine":{"cpus":1,"memory_mib":256},
  "root":{"image":{"image":{"path":"/images/x.sqfs","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}}},
  "command":{"argv":["true"],"cwd":"/","timeout_ms":1000}}"#;

#[test]
fn a_backend_the_setup_has_no_section_for_is_refused_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let setup = write(dir.path(), "setup.json", r#"{"format":"microvm-setup/1"}"#);
    let spec = write(dir.path(), "spec.json", SPEC);
    let run_dir = dir.path().join("run");
    let output = microvm()
        .args(["run", "--backend", "libkrun", "--setup"])
        .arg(&setup)
        .arg("--run-dir")
        .arg(&run_dir)
        .arg(&spec)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no section for libkrun"), "{stderr}");
    assert!(!run_dir.exists());
}

#[test]
fn no_backend_is_chosen_for_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let spec = write(dir.path(), "spec.json", SPEC);
    for args in [vec!["run"], vec!["run", "--backend", "auto"]] {
        let output = microvm().args(&args).arg(&spec).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn a_spec_that_is_not_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let setup = write(dir.path(), "setup.json", r#"{"format":"microvm-setup/1"}"#);
    let spec = write(
        dir.path(),
        "spec.json",
        r#"{"format":"microvm-spec/1","network":true}"#,
    );
    let output = microvm()
        .args(["run", "--backend", "firecracker", "--setup"])
        .arg(&setup)
        .arg(&spec)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
}
