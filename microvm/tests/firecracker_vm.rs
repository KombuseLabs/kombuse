//! Runs in real microVMs. They need `/dev/kvm`, the downloads of
//! `microvm fetch` and the guest programs of `microvm build init`, so they
//! are ignored by default; run them with
//!
//! ```sh
//! microvm build init --out /tmp/guest
//! MICROVM_TEST_GUEST=/tmp/guest cargo test --release -p kombuse-microvm --features firecracker,conformance --test firecracker_vm -- --ignored
//! ```
//!
//! `MICROVM_FIRECRACKER_CACHE` names the cache; without it,
//! `~/.cache/microvm/firecracker`. No network: the image is made here, a
//! directory with the static test program `probe`, packed with
//! `mksquashfs`.

use std::path::{Path, PathBuf};
use std::process::Command;

use microvm::backend::{Prepared, prepare};
use microvm::conformance::{Action, Harness, run_all};
use microvm::firecracker::{Firecracker, Launch};
use microvm::initramfs::{Entry, newc};
use microvm::result::Outcome;
use microvm::spec::{GuestFile, Machine, Root, Spec, User};
use microvm::{Artifact, RunResult, hash};

fn guest() -> PathBuf {
    PathBuf::from(
        std::env::var_os("MICROVM_TEST_GUEST")
            .expect("MICROVM_TEST_GUEST names the directory `microvm build init --out` made"),
    )
}

fn cache() -> PathBuf {
    match std::env::var_os("MICROVM_FIRECRACKER_CACHE") {
        Some(cache) => PathBuf::from(cache),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME is set"))
            .join(".cache/microvm/firecracker"),
    }
}

fn pin(path: PathBuf) -> Artifact {
    let sha256 = hash::sha256_file(&path).unwrap();
    Artifact {
        path,
        version: None,
        sha256,
    }
}

/// The backend, with an initramfs packed here from the guest's init.
async fn firecracker(dir: &Path) -> Firecracker {
    let init = std::fs::read(guest().join("microvm-init")).unwrap();
    let archive = newc(&[Entry {
        name: "init",
        mode: 0o100_755,
        data: &init,
    }]);
    let path = dir.join("initramfs.cpio");
    std::fs::write(&path, archive).unwrap();
    let launch = Launch::from_cache(&cache(), pin(path))
        .await
        .expect("run `microvm fetch` first");
    Firecracker::new(launch)
}

/// A squashfs image holding `/probe` and `/etc/motd`.
fn image(dir: &Path) -> Artifact {
    let root = dir.join("image-root");
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::copy(guest().join("probe"), root.join("probe")).unwrap();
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
            memory_mib: 256,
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
    backend: Firecracker,
    image: Artifact,
}

impl Harness for Vm {
    type Backend = Firecracker;

    fn backend(&self) -> &Firecracker {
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

async fn run(backend: &Firecracker, spec: Spec, dir: &Path) -> RunResult {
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

#[tokio::test]
#[ignore = "needs /dev/kvm, `microvm fetch` and MICROVM_TEST_GUEST"]
async fn firecracker_passes_the_conformance_suite() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let vm = Vm {
        backend: firecracker(&dir).await,
        image: image(&dir),
    };
    run_all(&vm, &dir.join("suite")).await;
}

#[tokio::test]
#[ignore = "needs /dev/kvm, `microvm fetch` and MICROVM_TEST_GUEST"]
async fn a_program_that_is_not_there_exits_with_127_as_in_a_shell() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = firecracker(&dir).await;
    let image = image(&dir);
    let r = run(
        &backend,
        spec(&image, &["nothere"], 10_000),
        &dir.join("run"),
    )
    .await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(127)),
        "{r:?}"
    );
    assert!(read(dir.join("run/out/stderr")).contains("nothere: not found"));
}

#[tokio::test]
#[ignore = "needs /dev/kvm, `microvm fetch` and MICROVM_TEST_GUEST"]
async fn an_image_that_is_no_file_system_fails_the_guest() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = firecracker(&dir).await;
    std::fs::write(dir.join("junk.img"), vec![0x5a; 1 << 20]).unwrap();
    let junk = pin(dir.join("junk.img"));
    let r = run(
        &backend,
        spec(&junk, &["/probe", "exit", "0"], 10_000),
        &dir.join("run"),
    )
    .await;
    assert_eq!(r.outcome, Outcome::GuestFailed, "{r:?}");
    assert_eq!(r.exit_code, None);
    assert!(read(dir.join("run/console.log")).contains("microvm-init: mount the image"));
}

#[tokio::test]
#[ignore = "needs /dev/kvm, `microvm fetch` and MICROVM_TEST_GUEST"]
async fn the_command_runs_as_its_user_with_guest_files_under_job() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = firecracker(&dir).await;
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
            "can-write",
            "/job/hidden/tests.txt",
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
        "1000:1000\na guest file\nno /job/hidden/tests.txt\n"
    );
}

#[tokio::test]
#[ignore = "needs /dev/kvm, `microvm fetch` and MICROVM_TEST_GUEST"]
async fn an_upper_layer_is_kept_after_an_exit_with_0_and_is_a_layer_of_the_next_run() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = firecracker(&dir).await;
    let image = image(&dir);

    let mut first = spec(
        &image,
        &["/probe", "do", "write", "/etc/added", "by the first run"],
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

    let mut second = spec(
        &image,
        &["/probe", "do", "cat", "/etc/added", ";", "cat", "/etc/motd"],
        10_000,
    );
    if let Root::Image { layers, .. } = &mut second.root {
        layers.push(pin(layer));
    }
    let r = run(&backend, second, &dir.join("second")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?}"
    );
    assert_eq!(
        read(dir.join("second/out/stdout")),
        "by the first run\nfrom the image\n"
    );
    assert!(r.pins.contains_key("layer0"));

    let mut failed = spec(&image, &["/probe", "exit", "3"], 10_000);
    let not_kept = dir.join("not-kept.ext4");
    if let Root::Image { keep_upper, .. } = &mut failed.root {
        *keep_upper = Some(not_kept.clone());
    }
    let r = run(&backend, failed, &dir.join("failed")).await;
    assert_eq!(r.kept_upper, Some(false), "{r:?}");
    assert!(!not_kept.exists());
}

#[tokio::test]
#[ignore = "needs /dev/kvm, `microvm fetch` and MICROVM_TEST_GUEST"]
async fn a_port_reaches_a_unix_socket_of_the_host() {
    use std::io::{BufRead as _, Write as _};
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = firecracker(&dir).await;
    let image = image(&dir);
    let socket = dir.join("host.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut line = String::new();
            let mut reader = std::io::BufReader::new(&stream);
            let _ = reader.read_line(&mut line);
            let _ = (&stream).write_all(format!("host saw {}", line).as_bytes());
        }
    });
    let mut s = spec(
        &image,
        &["/probe", "do", "connect", "8080", "hello\\r\\n"],
        10_000,
    );
    s.ways_out.ports.push(microvm::spec::Port {
        guest: 8080,
        to: microvm::spec::PortTarget::Unix(socket),
    });
    let r = run(&backend, s, &dir.join("run")).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "{r:?}"
    );
    assert_eq!(read(dir.join("run/out/stdout")), "host saw hello\n");
    let sockets: Vec<_> = std::fs::read_dir(dir.join("run"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("v.sock"))
        .collect();
    assert!(sockets.is_empty(), "the run's sockets are removed");
}

#[tokio::test]
#[ignore = "needs /dev/kvm, `microvm fetch`, MICROVM_TEST_GUEST and fence 0.3.0"]
async fn the_egress_tunnels_what_it_allows_and_refuses_the_rest() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let mut backend = firecracker(&dir).await;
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
        10_000,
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
    assert_eq!(egress.refused_targets["example.com:443"], 1);
    assert_eq!(egress.would_deny, None);
}

#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn stop_keeps_state_for_the_next_run_but_cancel_discards_it() {
    use microvm::backend::Control;
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let backend = firecracker(&dir).await;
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
    let backend = firecracker(&dir).await;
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
    let backend = firecracker(&dir).await;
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
    let backend = firecracker(&dir).await;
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
    let backend = firecracker(&dir).await;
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
    let backend = firecracker(&dir).await;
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
