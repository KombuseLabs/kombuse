//! Runs in real microVMs on libkrun. They need `/dev/kvm`, Landlock ABI 6
//! or newer, libkrun 1.19.8 built with block devices, the kernel of
//! `microvm build kernel` and the guest programs of `microvm build init`,
//! so they are ignored by default; run them with
//!
//! ```sh
//! MICROVM_TEST_GUEST=<microvm build init's dir> \
//! MICROVM_TEST_KRUN_BLK_LIBRARY=<libkrun.so> \
//! MICROVM_TEST_KRUN_GUEST_KERNEL=<microvm build kernel's vmlinux> \
//! cargo test --release -p kombuse-microvm --features libkrun,conformance --test libkrun_vm -- --ignored
//! ```
//!
//! The worker is the one `cargo` builds beside the tests
//! (`target/<profile>/microvm-krun-worker`), or `MICROVM_TEST_KRUN_WORKER`.
//!
//! On macOS (Apple Silicon) they run on the Hypervisor framework instead of
//! KVM, with the Seatbelt profile instead of Landlock: the library is
//! `libkrun.dylib`, the kernel the aarch64 `Image`, and the worker a copy
//! signed with the hypervisor entitlement, named by
//! `MICROVM_TEST_KRUN_WORKER` (`codesign --force --sign - --entitlements
//! worker/macos/hypervisor.entitlements <copy>`; the one cargo builds is
//! not signed, and makes no VM). `mke2fs`, `debugfs` and `e2fsck` have to
//! be on `PATH` (Homebrew's e2fsprogs is not, by itself). The egress test
//! fails there: fence is a Linux program.

use std::path::{Path, PathBuf};
use std::process::Command;

use microvm::backend::{Prepared, prepare};
use microvm::conformance::{Action, Harness, run_all};
use microvm::initramfs::{Entry, newc};
use microvm::libkrun::{Launch, Libkrun};
use microvm::result::Outcome;
use microvm::spec::{GuestFile, Machine, Root, Spec, User};
use microvm::{Artifact, RunResult, hash};

fn var(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
}

fn pin(path: PathBuf) -> Artifact {
    let sha256 = hash::sha256_file(&path).unwrap();
    Artifact {
        path,
        version: None,
        sha256,
    }
}

fn worker() -> PathBuf {
    std::env::var_os("MICROVM_TEST_KRUN_WORKER").map_or_else(
        || {
            // The profile's directory: the nearest above the test program
            // (in `deps/` up to cargo 1.99, deeper below `build/` from 1.100
            // on) that has the worker.
            let exe = std::env::current_exe().unwrap();
            exe.ancestors()
                .skip(1)
                .map(|dir| dir.join("microvm-krun-worker"))
                .find(|path| path.is_file())
                .unwrap_or_else(|| panic!("no microvm-krun-worker above {}", exe.display()))
        },
        PathBuf::from,
    )
}

async fn libkrun(dir: &Path) -> Libkrun {
    let init = std::fs::read(var("MICROVM_TEST_GUEST").join("microvm-init")).unwrap();
    let archive = newc(&[Entry {
        name: "init",
        mode: 0o100_755,
        data: &init,
    }]);
    std::fs::write(dir.join("initramfs.cpio"), archive).unwrap();
    let launch = Launch {
        library: pin(var("MICROVM_TEST_KRUN_BLK_LIBRARY")),
        kernel: pin(var("MICROVM_TEST_KRUN_GUEST_KERNEL")),
        initramfs: pin(dir.join("initramfs.cpio")),
        worker: pin(worker()),
    };
    launch.verify().await.unwrap();
    let backend = Libkrun::new(launch);
    // A directory with the four e2fsprogs programs (a macOS build of
    // `microvm build e2fsprogs`); without it, those of PATH.
    match std::env::var_os("MICROVM_TEST_E2FSPROGS") {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            backend.with_e2fsprogs(microvm::e2fsprogs::E2fsprogs {
                mke2fs: pin(dir.join("mke2fs")),
                e2fsck: pin(dir.join("e2fsck")),
                debugfs: pin(dir.join("debugfs")),
                resize2fs: pin(dir.join("resize2fs")),
            })
        }
        None => backend,
    }
}

fn image(dir: &Path) -> Artifact {
    let root = dir.join("image-root");
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::copy(var("MICROVM_TEST_GUEST").join("probe"), root.join("probe")).unwrap();
    std::fs::write(root.join("etc/motd"), "from the image").unwrap();
    std::fs::create_dir_all(root.join("etc/base-dir")).unwrap();
    std::fs::write(root.join("etc/base-dir/hidden"), "base child").unwrap();
    let image = dir.join("test.sqfs");
    let status = Command::new("mksquashfs")
        .arg(&root)
        .arg(&image)
        .args(["-quiet", "-no-progress", "-all-root"])
        .status()
        .unwrap();
    assert!(status.success());
    pin(image)
}

fn spec(image: &Artifact, argv: &[&str], timeout_ms: u64) -> Spec {
    Spec::new(
        Machine {
            cpus: 1,
            memory_mib: 512,
        },
        Root::Image {
            image: image.clone(),
            layers: vec![],
            keep_upper: None,
        },
        argv.iter().map(|arg| (*arg).to_owned()).collect(),
        "/job/tree",
        timeout_ms,
    )
}

struct Vm {
    backend: Libkrun,
    image: Artifact,
}

impl Harness for Vm {
    type Backend = Libkrun;

    fn backend(&self) -> &Libkrun {
        &self.backend
    }

    fn spec(&self, action: &Action, timeout_ms: u64) -> Spec {
        let argv: Vec<String> = match action {
            Action::Exit(code) => vec!["exit".into(), code.to_string()],
            Action::Echo(text) => vec!["echo".into(), text.clone()],
            Action::Sleep(ms) => vec!["sleep".into(), ms.to_string()],
            Action::Write { path, text } => {
                vec!["do".into(), "write".into(), path.clone(), text.clone()]
            }
        };
        let mut spec = spec(&self.image, &["/probe"], timeout_ms);
        spec.command.argv.extend(argv);
        spec
    }
}

async fn run(backend: &Libkrun, spec: Spec, dir: &Path) -> RunResult {
    prepare(backend, spec, dir)
        .await
        .unwrap()
        .run(std::future::pending())
        .await
        .unwrap()
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn tempdir() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(temp.path()).unwrap();
    (temp, path)
}

#[tokio::test]
#[ignore = "needs /dev/kvm, libkrun and MICROVM_TEST_* (see the module)"]
async fn libkrun_passes_the_conformance_suite() {
    let (_temp, dir) = tempdir();
    let vm = Vm {
        backend: libkrun(&dir).await,
        image: image(&dir),
    };
    run_all(&vm, &dir.join("suite")).await;
}

#[tokio::test]
#[ignore = "needs /dev/kvm, libkrun and MICROVM_TEST_* (see the module)"]
async fn the_worker_is_confined_and_the_command_runs_as_its_user() {
    let (_temp, dir) = tempdir();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    std::fs::write(dir.join("hidden.txt"), "a guest file").unwrap();
    let mut s = spec(
        &image,
        &[
            "/probe",
            "do",
            "id",
            ";",
            "cat",
            "/job/hidden/tests.txt",
            ";",
            "cat",
            "/etc/motd",
        ],
        10_000,
    );
    s.command.user = Some(User {
        uid: 1000,
        gid: 1000,
    });
    s.files = vec![GuestFile {
        guest_path: "/job/hidden/tests.txt".into(),
        artifact: pin(dir.join("hidden.txt")),
    }];
    let r = run(&backend, s, &dir.join("run")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?}"
    );
    assert_eq!(
        read(dir.join("run/out/stdout")),
        "1000:1000\na guest file\nfrom the image\n"
    );
    let log = read(dir.join("run/worker.log"));
    assert!(
        log.contains("MICROVM_CONFINEMENT v1 checks=passed"),
        "{log}"
    );
    assert!(
        log.contains("MICROVM_CONFINEMENT thread-checks=passed"),
        "{log}"
    );
    for pin in ["library", "kernel", "initramfs", "worker", "image"] {
        assert!(r.pins.contains_key(pin), "{pin}");
    }
}

/// A fresh ext4 disk is zeroed in the background once mounted (the guest
/// kernel's `ext4lazyinit`, within seconds): write-zeroes requests, which
/// libkrun answers with `fallocate` on the disk's file. The confined worker
/// has to allow it, or the guest sees I/O errors on its own disks.
#[tokio::test]
#[ignore = "needs /dev/kvm, libkrun and MICROVM_TEST_* (see the module)"]
async fn a_confined_guest_discards_and_zeroes_its_disks_without_io_errors() {
    let (_temp, dir) = tempdir();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let s = spec(&image, &["/probe", "sleep", "8000"], 30_000);
    let r = run(&backend, s, &dir.join("run")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?}"
    );
    let log = read(dir.join("run/worker.log"));
    assert!(
        log.contains("MICROVM_CONFINEMENT v1 checks=passed"),
        "{log}"
    );
    assert!(!log.contains("error processing request"), "{log}");
    let console = read(dir.join("run/console.log"));
    assert!(!console.contains("I/O error"), "{console}");
}

#[tokio::test]
#[ignore = "needs /dev/kvm, libkrun and MICROVM_TEST_* (see the module)"]
async fn an_upper_layer_kept_on_libkrun_is_a_layer_of_the_next_run() {
    let (_temp, dir) = tempdir();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let mut first = spec(
        &image,
        &["/probe", "do", "write", "/etc/added", "kept"],
        10_000,
    );
    let layer = dir.join("layer.ext4");
    if let Root::Image { keep_upper, .. } = &mut first.root {
        *keep_upper = Some(layer.clone());
    }
    let r = run(&backend, first, &dir.join("first")).await;
    assert_eq!(
        (r.outcome, r.kept_upper),
        (Outcome::Exited, Some(true)),
        "{r:?}"
    );
    let mut second = spec(&image, &["/probe", "do", "cat", "/etc/added"], 10_000);
    if let Root::Image { layers, .. } = &mut second.root {
        layers.push(pin(layer));
    }
    let r = run(&backend, second, &dir.join("second")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?}"
    );
    assert_eq!(read(dir.join("second/out/stdout")), "kept\n");
}

#[tokio::test]
#[ignore = "needs /dev/kvm, libkrun and MICROVM_TEST_* (see the module)"]
async fn ports_reach_a_unix_socket_and_a_tcp_address_of_the_host() {
    use std::io::{BufRead as _, Write as _};
    let (_temp, dir) = tempdir();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let answer = |stream: &mut dyn std::io::Read, tag: &str| -> String {
        let mut line = String::new();
        let _ = std::io::BufReader::new(stream).read_line(&mut line);
        format!("pong from {tag}: {}\n", line.trim_end())
    };
    let socket = dir.join("host.sock");
    let unix = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for mut stream in unix.incoming().flatten() {
            let reply = answer(&mut stream, "A");
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_port = tcp.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in tcp.incoming().flatten() {
            let reply = answer(&mut stream, "B");
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    let mut s = spec(
        &image,
        &[
            "/probe",
            "do",
            "connect",
            "8080",
            "hello\\r\\n",
            ";",
            "connect",
            "8081",
            "hi\\r\\n",
            ";",
            "connect",
            "8082",
            "nobody\\r\\n",
        ],
        20_000,
    );
    s.ways_out.ports = vec![
        microvm::spec::Port {
            guest: 8080,
            to: microvm::spec::PortTarget::Unix(socket),
        },
        microvm::spec::Port {
            guest: 8081,
            to: microvm::spec::PortTarget::Tcp(format!("127.0.0.1:{tcp_port}")),
        },
    ];
    let r = run(&backend, s, &dir.join("run")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?} {}",
        read(dir.join("run/out/stderr"))
    );
    assert_eq!(
        read(dir.join("run/out/stdout")),
        "pong from A: hello\npong from B: hi\ncannot connect\n"
    );
}

#[tokio::test]
#[ignore = "needs /dev/kvm, libkrun, MICROVM_TEST_* (see the module) and fence 0.3.0"]
async fn the_egress_tunnels_what_it_allows_and_refuses_the_rest() {
    let (_temp, dir) = tempdir();
    let mut backend = libkrun(&dir).await;
    if let Some(fence) = std::env::var_os("MICROVM_FENCE") {
        backend = backend.with_fence(PathBuf::from(fence));
    }
    let image = image(&dir);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            drop(stream);
        }
    });
    let allowed = format!("CONNECT 127.0.0.1:{port} HTTP/1.1\\r\\n\\r\\n");
    let mut s = spec(
        &image,
        &[
            "/probe",
            "do",
            "connect",
            "3128",
            &allowed,
            ";",
            "connect",
            "3128",
            "CONNECT example.com:443 HTTP/1.1\\r\\n\\r\\n",
        ],
        20_000,
    );
    s.ways_out.egress = Some(microvm::spec::Egress {
        allow: vec![format!("127.0.0.1:{port}")],
        learn: false,
    });
    let r = run(&backend, s, &dir.join("run")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?} {}",
        read(dir.join("run/out/stderr"))
    );
    assert_eq!(
        read(dir.join("run/out/stdout")),
        "HTTP/1.1 200 Connection Established\nHTTP/1.1 403 Forbidden\n"
    );
    let egress = r.egress.expect("the ledger was counted");
    assert_eq!((egress.allowed, egress.refused), (1, 1));
    assert!(read(dir.join("run/worker.log")).contains("MICROVM_CONFINEMENT v1 checks=passed"));
}

#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn stop_keeps_state_for_the_next_run_but_cancel_discards_it() {
    use microvm::backend::Control;
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let layer = dir.join("stopped.ext4");
    let mut first = spec(
        &image,
        &[
            "/probe",
            "do",
            "write",
            "/etc/saved",
            "saved before stop",
            ";",
            "sleep",
            "30000",
        ],
        40_000,
    );
    if let Root::Image { keep_upper, .. } = &mut first.root {
        *keep_upper = Some(layer.clone());
    }
    let started = std::time::Instant::now();
    let r = prepare(&backend, first.clone(), &dir.join("stopped"))
        .await
        .unwrap()
        .run_control(Control {
            stop: async {
                tokio::time::sleep(Duration::from_secs(2)).await;
            },
            cancel: std::future::pending(),
        })
        .await
        .unwrap();
    assert_eq!(
        (r.outcome, r.kept_upper),
        (Outcome::Stopped, Some(true)),
        "{r:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(18));
    let mut second = spec(&image, &["/probe", "do", "cat", "/etc/saved"], 10_000);
    if let Root::Image { layers, .. } = &mut second.root {
        layers.push(pin(layer));
    }
    let r = run(&backend, second, &dir.join("resumed")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("resumed/out/stdout")).unwrap(),
        "saved before stop\n"
    );
    let discarded = dir.join("discarded.ext4");
    if let Root::Image { keep_upper, .. } = &mut first.root {
        *keep_upper = Some(discarded.clone());
    }
    let r = prepare(&backend, first, &dir.join("cancelled"))
        .await
        .unwrap()
        .run_control(Control {
            stop: std::future::pending(),
            cancel: async {
                tokio::time::sleep(Duration::from_secs(2)).await;
            },
        })
        .await
        .unwrap();
    assert_eq!(
        (r.outcome, r.kept_upper),
        (Outcome::Cancelled, Some(false)),
        "{r:?}"
    );
    assert!(!discarded.exists());
}

#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn a_root_home_survives_a_new_vm_for_an_unprivileged_user() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let layer = dir.join("home.ext4");
    let mut first = spec(
        &image,
        &["/probe", "do", "write-home", "my persisted home"],
        10_000,
    );
    first.command.home = microvm::spec::Home::Root;
    first.command.user = Some(User {
        uid: 1000,
        gid: 1000,
    });
    if let Root::Image { keep_upper, .. } = &mut first.root {
        *keep_upper = Some(layer.clone());
    }
    let r = run(&backend, first.clone(), &dir.join("first-home")).await;
    assert_eq!(
        (r.outcome, r.exit_code, r.kept_upper),
        (Outcome::Exited, Some(0), Some(true)),
        "{r:?}"
    );
    first.command.argv = vec!["/probe".into(), "do".into(), "cat-home".into()];
    if let Root::Image {
        layers, keep_upper, ..
    } = &mut first.root
    {
        layers.push(pin(layer));
        *keep_upper = None;
    }
    let r = run(&backend, first, &dir.join("second-home")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("second-home/out/stdout")).unwrap(),
        "my persisted home\n"
    );
}

#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn a_project_imported_into_the_root_survives_and_exports_with_exclusions() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let source = dir.join("source");
    std::fs::create_dir_all(source.join("node_modules")).unwrap();
    std::fs::write(source.join("main.rs"), "original").unwrap();
    std::fs::write(source.join("node_modules/dependency"), "excluded").unwrap();
    std::fs::write(source.join("state.tmp"), "excluded suffix").unwrap();
    std::os::unix::fs::symlink("main.rs", source.join("link")).unwrap();
    let layer = dir.join("project.ext4");
    let mut first = spec(
        &image,
        &["/probe", "do", "write", "/workspace/main.rs", "edited"],
        10_000,
    );
    first.command.user = Some(User {
        uid: 1000,
        gid: 1000,
    });
    first.command.cwd = "/workspace".into();
    first.tree = Some(microvm::spec::Tree {
        input: Some(microvm::tree::identify(&source).unwrap()),
        at: Some("/workspace".into()),
        output: false,
        exclude: Vec::new(),
    });
    if let Root::Image { keep_upper, .. } = &mut first.root {
        *keep_upper = Some(layer.clone());
    }
    let r = run(&backend, first.clone(), &dir.join("import")).await;
    assert_eq!(
        (r.outcome, r.exit_code, r.kept_upper),
        (Outcome::Exited, Some(0), Some(true)),
        "{r:?}"
    );
    assert_eq!(
        std::fs::read_to_string(source.join("main.rs")).unwrap(),
        "original"
    );
    first.command.argv = vec!["/probe".into(), "echo".into(), "capture".into()];
    if let Root::Image {
        layers, keep_upper, ..
    } = &mut first.root
    {
        layers.push(pin(layer));
        *keep_upper = None;
    }
    let tree = first.tree.as_mut().unwrap();
    tree.input = None;
    tree.output = true;
    tree.exclude = vec!["node_modules".into(), "*.tmp".into()];
    let r = run(&backend, first, &dir.join("capture")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?}"
    );
    assert!(r.tree_sha256.is_some());
    let exported = dir.join("capture/out/tree");
    assert_eq!(
        std::fs::read_to_string(exported.join("main.rs")).unwrap(),
        "edited"
    );
    assert_eq!(
        std::fs::read_link(exported.join("link")).unwrap(),
        Path::new("main.rs")
    );
    assert!(!exported.join("node_modules").exists());
    assert!(!exported.join("state.tmp").exists());
}

#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn host_connections_reach_only_declared_guest_services_and_stop_closes_them() {
    use microvm::backend::Control;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let socket = dir.join("in.sock");
    let absent = dir.join("absent.sock");
    let mut s = spec(&image, &["/probe", "do", "serve", "2222"], 30_000);
    s.ways_in = vec![
        microvm::spec::PortIn {
            guest: 2222,
            from: socket.clone(),
        },
        microvm::spec::PortIn {
            guest: 2223,
            from: absent.clone(),
        },
    ];
    let prepared = prepare(&backend, s, &dir.join("incoming")).await.unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let run = prepared.run_control(Control {
        stop: async {
            let _ = stopped.await;
        },
        cancel: std::future::pending(),
    });
    let client = async {
        let mut connected = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(mut client) = tokio::net::UnixStream::connect(&socket).await {
                    let probe = async {
                        client.write_all(b"ping").await?;
                        let mut answer = [0u8; 4];
                        client.read_exact(&mut answer).await?;
                        std::io::Result::Ok(answer)
                    };
                    if let Ok(Ok(answer)) =
                        tokio::time::timeout(Duration::from_secs(1), probe).await
                    {
                        assert_eq!(&answer, b"ping");
                        break client;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("incoming echo became ready");
        let payload = vec![0x5a; 1024 * 1024];
        let mut answer = vec![0; payload.len()];
        {
            let (mut reader, mut writer) = connected.split();
            let transfer = async {
                tokio::try_join!(writer.write_all(&payload), reader.read_exact(&mut answer))
            };
            tokio::time::timeout(Duration::from_secs(10), transfer)
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(answer, payload);
        let mut missing = tokio::net::UnixStream::connect(&absent).await.unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), missing.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        stop.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(16), connected.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    };
    let (result, ()) = tokio::join!(run, client);
    assert_eq!(result.unwrap().outcome, Outcome::Stopped);
    assert!(!socket.exists());
    assert!(!absent.exists());
}

#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn a_blocked_data_stream_does_not_block_stop() {
    use microvm::backend::Control;
    use microvm::spec::{Port, PortTarget};
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = spec(&image, &["/probe", "do", "flood", "5555"], 30_000);
    s.ways_out.ports = vec![Port {
        guest: 5555,
        to: PortTarget::Tcp(server.local_addr().unwrap().to_string()),
    }];
    let prepared = prepare(&backend, s, &dir.join("blocked-data"))
        .await
        .unwrap();
    let held = std::sync::Mutex::new(None);
    let stop = async {
        let (blocked, _) = tokio::time::timeout(Duration::from_secs(10), server.accept())
            .await
            .unwrap()
            .unwrap();
        // Keep the target open without reading until the VM has ended.
        tokio::time::sleep(Duration::from_millis(500)).await;
        *held.lock().unwrap() = Some(blocked);
    };
    let r = prepared
        .run_control(Control {
            stop,
            cancel: std::future::pending(),
        })
        .await
        .unwrap();
    assert_eq!(r.outcome, Outcome::Stopped, "{r:?}");
}

#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn merging_states_is_equivalent_to_stacking_them() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let profile = dir.join("profile.ext4");
    let mut seed = spec(
        &image,
        &["/probe", "do", "write", "/etc/profile-only", "profile"],
        10_000,
    );
    if let Root::Image { keep_upper, .. } = &mut seed.root {
        *keep_upper = Some(profile.clone());
    }
    let r = run(&backend, seed, &dir.join("profile")).await;
    assert_eq!(r.kept_upper, Some(true), "{r:?}");
    let lower = dir.join("lower.ext4");
    let upper = dir.join("upper.ext4");
    let merged = dir.join("merged.ext4");
    let mut first = spec(
        &image,
        &[
            "/probe",
            "do",
            "write",
            "/etc/state-only",
            "delete later",
            ";",
            "write",
            "/etc/pair1",
            "hardlinked lower",
            ";",
            "hardlink",
            "/etc/pair1",
            "/etc/pair2",
            ";",
            "xattr",
            "/etc/pair1",
            "user.test",
            "lower attribute",
            ";",
            "write",
            "/etc/metadata",
            "acl and capability",
            ";",
            "xattr-hex",
            "/etc/metadata",
            "system.posix_acl_access",
            "0200000001000700ffffffff02000400e903000004000500ffffffff10000500ffffffff20000000ffffffff",
            ";",
            "xattr-hex",
            "/etc/metadata",
            "security.capability",
            "0100000200040000000000000000000000000000",
            ";",
            "chmod",
            "/etc/pair1",
            "4755",
            ";",
            "reset-dir",
            "/etc/base-dir",
            ";",
            "write",
            "/etc/replaced/old",
            "old child",
        ],
        20_000,
    );
    if let Root::Image {
        layers, keep_upper, ..
    } = &mut first.root
    {
        layers.push(pin(profile.clone()));
        *keep_upper = Some(lower.clone());
    }
    let r = run(&backend, first, &dir.join("first")).await;
    assert_eq!(
        (r.outcome, r.exit_code, r.kept_upper),
        (Outcome::Exited, Some(0), Some(true)),
        "{r:?}"
    );
    let mut second = spec(
        &image,
        &[
            "/probe",
            "do",
            "remove",
            "/etc/motd",
            ";",
            "remove",
            "/etc/state-only",
            ";",
            "remove",
            "/etc/profile-only",
            ";",
            "write",
            "/etc/up1",
            "hardlinked upper",
            ";",
            "hardlink",
            "/etc/up1",
            "/etc/up2",
            ";",
            "symlink",
            "up1",
            "/etc/symlink",
            ";",
            "xattr",
            "/etc/up1",
            "user.test",
            "upper attribute",
            ";",
            "write",
            "/etc/base-dir/another",
            "after opaque",
            ";",
            "reset-dir",
            "/etc/replaced",
        ],
        20_000,
    );
    if let Root::Image {
        layers, keep_upper, ..
    } = &mut second.root
    {
        layers.push(pin(profile.clone()));
        layers.push(pin(lower.clone()));
        *keep_upper = Some(upper.clone());
    }
    let r = run(&backend, second, &dir.join("second")).await;
    assert_eq!(
        (r.outcome, r.exit_code, r.kept_upper),
        (Outcome::Exited, Some(0), Some(true)),
        "{r:?}"
    );
    let merge = Spec::merge(
        Machine {
            cpus: 1,
            memory_mib: 256,
        },
        Root::Image {
            image: image.clone(),
            layers: vec![pin(profile.clone()), pin(lower.clone()), pin(upper.clone())],
            keep_upper: Some(merged.clone()),
        },
        30_000,
    );
    let r = run(&backend, merge, &dir.join("merge")).await;
    assert_eq!(
        (r.outcome, r.exit_code, r.kept_upper),
        (Outcome::Exited, Some(0), Some(true)),
        "{r:?}\n{}",
        std::fs::read_to_string(dir.join("merge/console.log")).unwrap_or_default()
    );
    for (name, inputs) in [
        (
            "stacked",
            vec![pin(profile.clone()), pin(lower.clone()), pin(upper.clone())],
        ),
        ("merged", vec![pin(profile.clone()), pin(merged.clone())]),
    ] {
        let mut inspect = spec(&image, &["/probe", "do", "manifest", "/etc"], 10_000);
        if let Root::Image { layers, .. } = &mut inspect.root {
            *layers = inputs;
        }
        let r = run(&backend, inspect, &dir.join(name)).await;
        assert_eq!(
            (r.outcome, r.exit_code),
            (Outcome::Exited, Some(0)),
            "{r:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("stacked/out/stdout")).unwrap(),
        std::fs::read_to_string(dir.join("merged/out/stdout")).unwrap()
    );
    let delta = dir.join("delta.ext4");
    let mut third = spec(
        &image,
        &[
            "/probe",
            "do",
            "write",
            "/etc/state-only",
            "recreated",
            ";",
            "remove",
            "/etc/pair1",
        ],
        10_000,
    );
    if let Root::Image {
        layers, keep_upper, ..
    } = &mut third.root
    {
        *layers = vec![pin(profile.clone()), pin(merged.clone())];
        *keep_upper = Some(delta.clone());
    }
    let r = run(&backend, third, &dir.join("third")).await;
    assert_eq!(r.kept_upper, Some(true), "{r:?}");
    let again = dir.join("again.ext4");
    let merge = Spec::merge(
        Machine {
            cpus: 1,
            memory_mib: 256,
        },
        Root::Image {
            image: image.clone(),
            layers: vec![
                pin(profile.clone()),
                pin(merged.clone()),
                pin(delta.clone()),
            ],
            keep_upper: Some(again.clone()),
        },
        30_000,
    );
    let r = run(&backend, merge, &dir.join("merge-again")).await;
    assert_eq!(r.kept_upper, Some(true), "{r:?}");
    for (name, inputs) in [
        (
            "stacked-again",
            vec![pin(profile.clone()), pin(merged), pin(delta)],
        ),
        ("merged-again", vec![pin(profile), pin(again)]),
    ] {
        let mut inspect = spec(&image, &["/probe", "do", "manifest", "/etc"], 10_000);
        if let Root::Image { layers, .. } = &mut inspect.root {
            *layers = inputs;
        }
        let r = run(&backend, inspect, &dir.join(name)).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("stacked-again/out/stdout")).unwrap(),
        std::fs::read_to_string(dir.join("merged-again/out/stdout")).unwrap()
    );
}

/// A tree whose names differ only in case comes back whole where the host
/// tells names apart by case (Linux), and is refused with the names where
/// it does not (APFS as macOS formats it), with nothing of it written.
#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn names_that_differ_only_in_case_come_back_or_are_refused_by_name() {
    let (_temp, dir) = tempdir();
    let backend = libkrun(&dir).await;
    let image = image(&dir);
    let mut spec = spec(
        &image,
        &[
            "/probe", "do", "write", "Foo", "upper", ";", "write", "foo", "lower",
        ],
        30_000,
    );
    spec.tree = Some(microvm::spec::Tree {
        at: None,
        exclude: Vec::new(),
        input: None,
        output: true,
    });
    let run_dir = dir.join("run");
    let r = run(&backend, spec, &run_dir).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?}"
    );
    let probe = dir.join("probe");
    std::fs::write(&probe, "").unwrap();
    let sensitive = !dir.join("PROBE").exists();
    std::fs::remove_file(&probe).unwrap();
    let out = run_dir.join("out/tree");
    if sensitive {
        assert_eq!(read(out.join("Foo")), "upper");
        assert_eq!(read(out.join("foo")), "lower");
        assert!(r.tree_sha256.is_some());
    } else {
        let reason = r.reason.unwrap_or_default();
        assert!(reason.contains(r#""Foo" and "foo""#), "{reason}");
        assert!(r.tree_sha256.is_none());
        assert!(!out.exists(), "nothing of the tree is written");
    }
}
