//! The Rust worker against the C worker it replaces: the same library,
//! kernel, initramfs and command line, booted once by each, must end the
//! same way, say the same on the guest's console and leave the same output
//! disk. Ignored by default: it needs `/dev/kvm`, libkrun 1.19.8 built twice
//! (without features, and with `blk` for the confined run), a kernel and an
//! initramfs whose init answers on the console, and the C worker. Each is
//! named by a variable:
//!
//! | variable | what |
//! | --- | --- |
//! | `MICROVM_TEST_C_WORKER` | the C worker program, at its last version |
//! | `MICROVM_TEST_C_WORKER_V1` | the C worker at its first version, for the unconfined boot: the last one loads `krun_add_disk` always and so cannot boot on a library without block devices |
//! | `MICROVM_TEST_KRUN_LIBRARY`, `…_KERNEL`, `…_INITRAMFS`, `…_CMDLINE` | the unconfined boot |
//! | `MICROVM_TEST_KRUN_BLK_LIBRARY`, `…_CONFINED_KERNEL`, `…_CONFINED_INITRAMFS`, `…_CONFINED_CMDLINE` | the confined boot |
//! | `MICROVM_TEST_KRUN_INPUT_DISK` | the confined boot's input disk, in the format its init reads |
//!
//! The command line is the one the C worker composes for that boot.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use microvm_krun_worker::{Artifact, sha256_file};
use microvm_krun_worker::{Config, Confine, Disk, FORMAT, KernelFormat, Limits};

fn var(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
}

fn text(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn pin(path: PathBuf) -> Artifact {
    let sha256 = sha256_file(&path).unwrap();
    Artifact {
        path,
        version: None,
        sha256,
    }
}

/// The Rust worker, which `cargo test` builds beside the tests.
fn rust_worker() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_microvm-krun-worker"))
}

/// What a boot left: the worker's exit status, the guest's own console
/// lines (not the kernel's, which carry times), the worker's log.
struct Boot {
    status: Option<i32>,
    guest: Vec<String>,
    log: String,
}

/// Starts `program` with `args` in `dir` as a supervisor does: an empty
/// environment, standard input a pipe held open, output to `worker.log`.
fn boot(dir: &Path, program: &Path, args: &[&std::ffi::OsStr]) -> Boot {
    let log = std::fs::File::create(dir.join("worker.log")).unwrap();
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let console = std::fs::read_to_string(dir.join("console.log")).unwrap_or_default();
    Boot {
        status: status.code(),
        guest: console
            .lines()
            .map(|line| line.trim_end_matches('\r').to_owned())
            .filter(|line| !line.starts_with('[') && !line.is_empty())
            .collect(),
        log: std::fs::read_to_string(dir.join("worker.log")).unwrap_or_default(),
    }
}

fn config(
    dir: &Path,
    library: &Artifact,
    kernel: &Artifact,
    initramfs: &Artifact,
    cmdline: String,
) -> Config {
    Config {
        format: FORMAT.into(),
        library: library.clone(),
        kernel: kernel.clone(),
        kernel_format: KernelFormat::Elf,
        initramfs: initramfs.clone(),
        cmdline,
        cpus: 1,
        memory_mib: 256,
        console: dir.join("console.log"),
        disks: vec![],
        ports: vec![],
        features: vec![],
        supervisor_pid: std::process::id(),
        limits: Limits {
            file_bytes: 8 << 20,
            address_space_bytes: 2 << 30,
            cpu_seconds: 125,
            descriptors: 128,
        },
        confine: None,
    }
}

fn write_config(dir: &Path, config: &Config) -> PathBuf {
    let path = dir.join("worker.json");
    std::fs::write(&path, serde_json::to_vec_pretty(config).unwrap()).unwrap();
    path
}

#[test]
#[ignore = "needs /dev/kvm, libkrun 1.19.8, the C worker and MICROVM_TEST_* (see the module)"]
fn an_unconfined_boot_ends_the_same_way_with_the_same_guest_lines() {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let library = pin(var("MICROVM_TEST_KRUN_LIBRARY"));
    let kernel = pin(var("MICROVM_TEST_KRUN_KERNEL"));
    let initramfs = pin(var("MICROVM_TEST_KRUN_INITRAMFS"));

    let c_dir = base.join("c");
    std::fs::create_dir(&c_dir).unwrap();
    let ppid = std::process::id().to_string();
    let c = boot(
        &c_dir,
        &var("MICROVM_TEST_C_WORKER_V1"),
        &[
            library.path.as_os_str(),
            kernel.path.as_os_str(),
            initramfs.path.as_os_str(),
            c_dir.join("console.log").as_os_str(),
            "x86_64".as_ref(),
            "exit".as_ref(),
            "elf".as_ref(),
            ppid.as_ref(),
        ],
    );

    let rust_dir = base.join("rust");
    std::fs::create_dir(&rust_dir).unwrap();
    let config = config(
        &rust_dir,
        &library,
        &kernel,
        &initramfs,
        text("MICROVM_TEST_KRUN_CMDLINE"),
    );
    let path = write_config(&rust_dir, &config);
    let rust = boot(&rust_dir, &rust_worker(), &[path.as_os_str()]);

    assert!(
        !c.guest.is_empty(),
        "the C worker's guest said nothing: {}",
        c.log
    );
    assert_eq!(rust.guest, c.guest, "guest lines; Rust log: {}", rust.log);
    assert_eq!(rust.status, c.status, "exit status; Rust log: {}", rust.log);
}

#[test]
#[ignore = "needs /dev/kvm, libkrun 1.19.8, the C worker and MICROVM_TEST_* (see the module)"]
fn a_confined_boot_passes_the_probes_and_leaves_the_same_output_disk() {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let library = pin(var("MICROVM_TEST_KRUN_BLK_LIBRARY"));
    let kernel = pin(var("MICROVM_TEST_KRUN_CONFINED_KERNEL"));
    let initramfs = pin(var("MICROVM_TEST_KRUN_CONFINED_INITRAMFS"));

    // The input disk, an empty output disk of the same size, and the
    // canary the probes must not open.
    let input = std::fs::read(var("MICROVM_TEST_KRUN_INPUT_DISK")).unwrap();
    let prepare = |dir: &Path| {
        std::fs::create_dir(dir).unwrap();
        std::fs::write(dir.join("input.raw"), &input).unwrap();
        std::fs::write(dir.join("output.raw"), vec![0u8; input.len()]).unwrap();
        std::fs::write(dir.join("denied-canary"), b"an invented canary\n").unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(
            dir.join("input.raw"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
    };

    let c_dir = base.join("c");
    prepare(&c_dir);
    let ppid = std::process::id().to_string();
    let c = boot(
        &c_dir,
        &var("MICROVM_TEST_C_WORKER"),
        &[
            library.path.as_os_str(),
            kernel.path.as_os_str(),
            initramfs.path.as_os_str(),
            c_dir.join("console.log").as_os_str(),
            "x86_64".as_ref(),
            "exit".as_ref(),
            "elf".as_ref(),
            ppid.as_ref(),
            c_dir.join("input.raw").as_os_str(),
            c_dir.join("output.raw").as_os_str(),
        ],
    );

    let rust_dir = base.join("rust");
    prepare(&rust_dir);
    let mut config = config(
        &rust_dir,
        &library,
        &kernel,
        &initramfs,
        text("MICROVM_TEST_KRUN_CONFINED_CMDLINE"),
    );
    config.features = vec![1];
    config.disks = vec![
        Disk {
            id: "input".into(),
            path: rust_dir.join("input.raw"),
            read_only: true,
        },
        Disk {
            id: "output".into(),
            path: rust_dir.join("output.raw"),
            read_only: false,
        },
    ];
    config.confine = Some(Confine {
        read: vec![rust_dir.join("input.raw")],
        write: vec![rust_dir.join("output.raw")],
        write_fds: vec![],
        canary: "denied-canary".into(),
        read_only_probe: rust_dir.join("input.raw"),
    });
    let path = write_config(&rust_dir, &config);
    let rust = boot(&rust_dir, &rust_worker(), &[path.as_os_str()]);

    assert!(c.log.contains("checks=passed"), "C: {}", c.log);
    assert!(
        rust.log.contains("MICROVM_CONFINEMENT v1 checks=passed")
            && rust
                .log
                .contains("MICROVM_CONFINEMENT thread-checks=passed"),
        "Rust: {}",
        rust.log
    );
    assert!(
        !c.guest.is_empty(),
        "the C worker's guest said nothing: {}",
        c.log
    );
    assert_eq!(rust.guest, c.guest, "guest lines; Rust log: {}", rust.log);
    assert_eq!(rust.status, c.status, "exit status; Rust log: {}", rust.log);
    assert_eq!(
        sha256_file(&rust_dir.join("output.raw")).unwrap(),
        sha256_file(&c_dir.join("output.raw")).unwrap(),
        "output disk"
    );
}
