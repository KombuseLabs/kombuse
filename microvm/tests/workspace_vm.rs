//! Opt-in real workspace lifecycle on either explicit backend. No network.
use microvm::backend::BackendId;
use microvm::backends::{AnyBackend, FirecrackerSetup, LibkrunSetup, Setup};
use microvm::initramfs::{Entry, newc};
use microvm::spec::{Home, Machine, Root, Spec, User};
use microvm::workspace::{Creation, Phase, Profile, Readiness, Request};
use microvm::{Artifact, hash};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

fn var(name: &str) -> PathBuf {
    std::env::var_os(name).expect(name).into()
}
fn pin(path: PathBuf) -> Artifact {
    Artifact {
        sha256: hash::sha256_file(&path).unwrap(),
        path,
        version: None,
    }
}
fn request(id: &str, dir: &Path) -> Request {
    Request {
        id: id.into(),
        expected_revision: microvm::workspace::inspect(dir).unwrap().revision,
    }
}
fn setup(dir: &Path, id: BackendId) -> Setup {
    let init = std::fs::read(var("MICROVM_TEST_GUEST").join("microvm-init")).unwrap();
    let archive = newc(&[Entry {
        name: "init",
        mode: 0o100755,
        data: &init,
    }]);
    let path = dir.join("initramfs.cpio");
    std::fs::write(&path, archive).unwrap();
    let initramfs = pin(path);
    Setup {
        format: microvm::backends::SETUP_FORMAT.into(),
        firecracker: match id {
            BackendId::Firecracker => Some(FirecrackerSetup {
                cache: var("MICROVM_FIRECRACKER_CACHE"),
                initramfs: initramfs.clone(),
                fence: None,
            }),
            _ => None,
        },
        libkrun: match id {
            BackendId::Libkrun => Some(LibkrunSetup {
                library: pin(var("MICROVM_TEST_KRUN_BLK_LIBRARY")),
                kernel: pin(var("MICROVM_TEST_KRUN_GUEST_KERNEL")),
                initramfs,
                worker: pin(var("MICROVM_TEST_KRUN_WORKER")),
                fence: None,
            }),
            _ => None,
        },
        // A directory with the four e2fsprogs programs, pinned (a macOS
        // build of `microvm build e2fsprogs`); without it, those of PATH.
        e2fsprogs: std::env::var_os("MICROVM_TEST_E2FSPROGS").map(|dir| {
            let dir = std::path::PathBuf::from(dir);
            microvm::e2fsprogs::E2fsprogs {
                mke2fs: pin(dir.join("mke2fs")),
                e2fsck: pin(dir.join("e2fsck")),
                debugfs: pin(dir.join("debugfs")),
                resize2fs: pin(dir.join("resize2fs")),
            }
        }),
        mksquashfs: std::env::var_os("MICROVM_TEST_MKSQUASHFS").map(|path| pin(path.into())),
    }
}
async fn backend(dir: &Path, id: BackendId) -> AnyBackend {
    setup(dir, id).backend(id).await.unwrap()
}
fn input(dir: &Path) -> Creation {
    let image_root = dir.join("image");
    std::fs::create_dir(&image_root).unwrap();
    std::fs::copy(
        var("MICROVM_TEST_GUEST").join("probe"),
        image_root.join("probe"),
    )
    .unwrap();
    let image = dir.join("image.sqfs");
    assert!(
        std::process::Command::new("mksquashfs")
            .arg(&image_root)
            .arg(&image)
            .args(["-quiet", "-no-progress", "-all-root"])
            .status()
            .unwrap()
            .success()
    );
    let project = dir.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("file.txt"), "original").unwrap();
    let mut session = Spec::new(
        Machine {
            cpus: 1,
            memory_mib: 256,
        },
        Root::Image {
            image: pin(image),
            layers: vec![],
            keep_upper: None,
        },
        vec![
            "/probe".into(),
            "do".into(),
            "pty".into(),
            ";".into(),
            "workspace-server".into(),
            "2222".into(),
        ],
        "/workspace",
        180_000,
    );
    session.command.home = Home::Root;
    session.command.user = Some(User {
        uid: 1000,
        gid: 1000,
    });
    let mut import = session.command.clone();
    import.argv = vec!["/probe".into(), "exit".into(), "0".into()];
    import.timeout_ms = 10_000;
    Creation {
        profile: Profile {
            incoming_ports: vec![],
            runtime: None,
            session,
            import,
            project_path: "/workspace".into(),
            exclude: vec!["node_modules".into()],
            readiness: Readiness {
                port: 2222,
                prefix: "WORKSPACE/1".into(),
                timeout_ms: 10_000,
            },
            maintenance_ms: 30_000,
            base_layers: None,
        },
        tree: microvm::tree::identify(&project).unwrap(),
    }
}
async fn ready(dir: &Path) -> microvm::workspace::Snapshot {
    tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            let s = microvm::workspace::inspect(dir).unwrap();
            if s.phase == Phase::Ready {
                return s;
            }
            assert!(s.error.is_none(), "workspace failed: {:?}", s.error);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}
async fn command(dir: &Path, generation: u64, line: &str) -> String {
    let stream = tokio::net::UnixStream::connect(microvm::workspace::endpoint(dir, generation))
        .await
        .unwrap();
    let mut stream = BufReader::new(stream);
    let mut banner = String::new();
    stream.read_line(&mut banner).await.unwrap();
    assert_eq!(banner, "WORKSPACE/1\n");
    stream
        .get_mut()
        .write_all(format!("{line}\n").as_bytes())
        .await
        .unwrap();
    let mut answer = String::new();
    stream.read_line(&mut answer).await.unwrap();
    answer
}
async fn lifecycle(id: BackendId) {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let b = Arc::new(backend(&root, id).await);
    let dir = root.join("workspace");
    let created = microvm::workspace::create(
        &*b,
        &dir,
        input(&root),
        &Request {
            id: "create".into(),
            expected_revision: 0,
        },
        std::future::pending(),
    )
    .await
    .unwrap();
    assert!(created.error.is_none(), "{created:?}");
    for cycle in 1..=2 {
        let (b, d, r) = (
            b.clone(),
            dir.clone(),
            request(&format!("start{cycle}"), &dir),
        );
        let owner = tokio::spawn(async move {
            microvm::workspace::own(&*b, &d, &r, std::future::pending()).await
        });
        let s = ready(&dir).await;
        if cycle == 1 {
            assert_eq!(
                command(
                    &dir,
                    s.generation,
                    "write /workspace/file.txt edited-in-guest"
                )
                .await,
                "ok\n"
            );
            assert_eq!(
                command(
                    &dir,
                    s.generation,
                    "write /home/1000/home.txt persistent-home"
                )
                .await,
                "ok\n"
            );
        } else {
            assert_eq!(
                command(&dir, s.generation, "read /workspace/file.txt").await,
                "edited-in-guest\n"
            );
            assert_eq!(
                command(&dir, s.generation, "read /home/1000/home.txt").await,
                "persistent-home\n"
            );
        }
        let stop = request(&format!("stop{cycle}"), &dir);
        let r = microvm::workspace::stop(&dir, &stop).await.unwrap();
        assert!(r.error.is_none(), "{r:?}");
        assert_eq!(r.phase, Phase::Stopped);
        assert_eq!(microvm::workspace::stop(&dir, &stop).await.unwrap(), r);
        assert!(owner.await.unwrap().unwrap().error.is_none());
    }
    let r = microvm::workspace::capture(&*b, &dir, &request("capture", &dir))
        .await
        .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    assert_eq!(
        std::fs::read_to_string(dir.join("captures/capture/out/tree/file.txt")).unwrap(),
        "edited-in-guest"
    );
}

#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn firecracker_workspace_persists_project_and_home_over_stop_start() {
    lifecycle(BackendId::Firecracker).await;
}
#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn libkrun_workspace_persists_project_and_home_over_stop_start() {
    lifecycle(BackendId::Libkrun).await;
}

fn cli(args: &[&str], directory: &Path, revision: Option<u64>) -> serde_json::Value {
    let mut command = std::process::Command::new(var("MICROVM_TEST_CLI"));
    command.args(args).arg(directory);
    if let Some(revision) = revision {
        command.arg("--revision").arg(revision.to_string());
    }
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}
async fn detached_owner_crash(id: BackendId) {
    let t = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(t.path()).unwrap();
    let dir = root.join("workspace");
    let mut creation = input(&root);
    creation.profile.runtime = Some(microvm::workspace::Runtime {
        backend: id,
        setup: setup(&root, id),
    });
    let file = root.join("creation.json");
    std::fs::write(&file, serde_json::to_vec(&creation).unwrap()).unwrap();
    let out = std::process::Command::new(var("MICROVM_TEST_CLI"))
        .args(["workspace", "create"])
        .arg(&file)
        .arg("--directory")
        .arg(&dir)
        .args(["--request-id", "create"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let before = microvm::workspace::inspect(&dir).unwrap();
    let mut owner = std::process::Command::new(var("MICROVM_TEST_CLI"))
        .args(["workspace", "own"])
        .arg(&dir)
        .args(["--request-id", "crash-start", "--revision"])
        .arg(before.revision.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let s = ready(&dir).await;
    assert_eq!(
        command(&dir, s.generation, "write /workspace/file.txt uncommitted").await,
        "ok\n"
    );
    let children = children_of(owner.id());
    assert!(!children.is_empty());
    owner.kill().unwrap();
    owner.wait().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if children.iter().all(|pid| ended(*pid)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("VMM survived its owner");
    let revision = microvm::workspace::inspect(&dir).unwrap().revision;
    cli(
        &["workspace", "reconcile", "--request-id", "recover"],
        &dir,
        Some(revision),
    );
    assert_eq!(microvm::workspace::inspect(&dir).unwrap().head, before.head);
    let revision = microvm::workspace::inspect(&dir).unwrap().revision;
    cli(
        &["workspace", "start", "--request-id", "restart"],
        &dir,
        Some(revision),
    );
    let s = ready(&dir).await;
    assert_eq!(
        command(&dir, s.generation, "read /workspace/file.txt").await,
        "original\n"
    );
    let stopped = cli(
        &["workspace", "stop", "--request-id", "stop"],
        &dir,
        Some(s.revision),
    );
    let settled = microvm::workspace::inspect(&dir).unwrap();
    assert_eq!(settled.phase, Phase::Stopped);
    // Replay after the owner process is gone: new CLI processes read the
    // published receipts and start nothing.
    assert_eq!(
        cli(
            &["workspace", "stop", "--request-id", "stop"],
            &dir,
            Some(s.revision)
        ),
        stopped
    );
    let restart = &settled.receipts["restart"];
    assert_eq!(
        cli(
            &["workspace", "start", "--request-id", "restart"],
            &dir,
            Some(restart.request.expected_revision),
        ),
        serde_json::to_value(restart).unwrap()
    );
    let after = microvm::workspace::inspect(&dir).unwrap();
    assert_eq!(
        (after.revision, after.generation, after.phase),
        (settled.revision, settled.generation, Phase::Stopped)
    );
}
#[tokio::test]
#[ignore = "needs KVM, CLI and pinned guest/backend artifacts"]
async fn firecracker_detached_owner_crash_and_cli_recovery() {
    detached_owner_crash(BackendId::Firecracker).await;
}
#[tokio::test]
#[ignore = "needs KVM, CLI and pinned guest/backend artifacts"]
async fn libkrun_detached_owner_crash_and_cli_recovery() {
    detached_owner_crash(BackendId::Libkrun).await;
}

async fn long_session(id: BackendId) {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let backend = Arc::new(backend(&root, id).await);
    let dir = root.join("workspace");
    let r = microvm::workspace::create(
        &*backend,
        &dir,
        input(&root),
        &Request {
            id: "create".into(),
            expected_revision: 0,
        },
        std::future::pending(),
    )
    .await
    .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    let (b, d, r) = (backend.clone(), dir.clone(), request("start", &dir));
    let owner =
        tokio::spawn(
            async move { microvm::workspace::own(&*b, &d, &r, std::future::pending()).await },
        );
    let s = ready(&dir).await;
    tokio::time::sleep(Duration::from_secs(125)).await;
    assert_eq!(
        command(
            &dir,
            s.generation,
            "write /workspace/long-session alive-after-125s"
        )
        .await,
        "ok\n"
    );
    let r = microvm::workspace::stop(&dir, &request("stop", &dir))
        .await
        .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    owner.await.unwrap().unwrap();
}
#[tokio::test]
#[ignore = "needs KVM and takes more than two minutes"]
async fn firecracker_workspace_stays_usable_beyond_two_minutes() {
    long_session(BackendId::Firecracker).await;
}
#[tokio::test]
#[ignore = "needs KVM and takes more than two minutes"]
async fn libkrun_workspace_stays_usable_beyond_two_minutes() {
    long_session(BackendId::Libkrun).await;
}

async fn create_at(root: &Path, b: &AnyBackend, creation: Creation) -> PathBuf {
    let dir = root.join("workspace");
    let r = microvm::workspace::create(
        b,
        &dir,
        creation,
        &Request {
            id: "create".into(),
            expected_revision: 0,
        },
        std::future::pending(),
    )
    .await
    .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    dir
}
type Owner = tokio::task::JoinHandle<anyhow::Result<microvm::workspace::Receipt>>;
fn own(b: &Arc<AnyBackend>, dir: &Path, id: &str) -> Owner {
    let (b, d, r) = (b.clone(), dir.to_path_buf(), request(id, dir));
    tokio::spawn(async move { microvm::workspace::own(&*b, &d, &r, std::future::pending()).await })
}
/// The children of the process `pid` that its first thread started.
#[cfg(target_os = "linux")]
fn children_of(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap()
        .split_whitespace()
        .map(|v| v.parse().unwrap())
        .collect()
}

/// Whether the process `pid` is gone, or ended and only waits to be reaped.
#[cfg(target_os = "linux")]
fn ended(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| {
        s.split_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with('Z'))
    })
}

/// The VMM process of a session: a child of this test process whose
/// working directory lies in the session's directory.
#[cfg(target_os = "linux")]
fn vmm(session: &Path) -> i32 {
    let mut found = vec![];
    for task in std::fs::read_dir("/proc/self/task").unwrap() {
        let children =
            std::fs::read_to_string(task.unwrap().path().join("children")).unwrap_or_default();
        for pid in children.split_whitespace() {
            if std::fs::read_link(format!("/proc/{pid}/cwd"))
                .is_ok_and(|cwd| cwd.starts_with(session))
            {
                found.push(pid.parse::<i32>().unwrap());
            }
        }
    }
    assert_eq!(found.len(), 1, "one VMM per session: {found:?}");
    found[0]
}

/// The children of the process `pid`. macOS has no `/proc`; its `libproc`
/// lists them.
#[cfg(target_os = "macos")]
fn children_of(pid: u32) -> Vec<u32> {
    let mut pids = [0 as libc::pid_t; 1024];
    // SAFETY: a buffer of the size named. The call answers with the number
    // of process ids it wrote.
    let count = unsafe {
        libc::proc_listchildpids(
            pid as libc::pid_t,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as libc::c_int,
        )
    };
    let count = usize::try_from(count).unwrap_or(0).min(pids.len());
    pids[..count]
        .iter()
        .filter(|pid| **pid > 0)
        .map(|pid| *pid as u32)
        .collect()
}

/// Whether the process `pid` is gone, or ended and only waits to be reaped.
#[cfg(target_os = "macos")]
fn ended(pid: u32) -> bool {
    // SAFETY: an all-zero record is valid to be filled, in a buffer of the
    // size named.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::pid_t,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    read != size || info.pbi_status == libc::SZOMB
}

/// The VMM process of a session: a child of this test process whose
/// working directory lies in the session's directory. The kernel names a
/// working directory by its real path, and macOS' temporary directory lies
/// behind a link.
#[cfg(target_os = "macos")]
fn vmm(session: &Path) -> i32 {
    let session = std::fs::canonicalize(session).unwrap();
    let found: Vec<i32> = children_of(std::process::id())
        .into_iter()
        .filter(|pid| {
            // SAFETY: as in `ended`.
            let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
            let read = unsafe {
                libc::proc_pidinfo(
                    *pid as libc::pid_t,
                    libc::PROC_PIDVNODEPATHINFO,
                    0,
                    (&raw mut info).cast(),
                    size,
                )
            };
            if read != size {
                return false;
            }
            // SAFETY: the kernel wrote a NUL-terminated path into the
            // record, which libc lays out as rows of 32 bytes.
            let cwd = unsafe { std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
            Path::new(std::ffi::OsStr::from_bytes(cwd.to_bytes())).starts_with(&session)
        })
        .map(|pid| pid as i32)
        .collect();
    assert_eq!(found.len(), 1, "one VMM per session: {found:?}");
    found[0]
}

async fn vmm_killed(id: BackendId) {
    let t = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(t.path()).unwrap();
    let b = Arc::new(backend(&root, id).await);
    let dir = create_at(&root, &b, input(&root)).await;
    let before = microvm::workspace::inspect(&dir).unwrap();
    let owner = own(&b, &dir, "start");
    let s = ready(&dir).await;
    assert_eq!(
        command(&dir, s.generation, "write /workspace/file.txt uncommitted").await,
        "ok\n"
    );
    let pid = vmm(&dir.join("sessions").join(s.generation.to_string()));
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    // The owner survives its VMM, records the loss and keeps the old head.
    let started = tokio::time::timeout(Duration::from_secs(30), owner)
        .await
        .expect("owner outlived its VMM without ending")
        .unwrap()
        .unwrap();
    assert!(started.error.is_none(), "{started:?}");
    let after = microvm::workspace::inspect(&dir).unwrap();
    assert_eq!(after.phase, Phase::Stopped);
    assert_eq!(after.head, before.head);
    // Killed from outside after it ran: a guest failure, never a launch
    // failure.
    assert!(
        after
            .error
            .as_deref()
            .is_some_and(|e| e.contains("GuestFailed")),
        "{:?}",
        after.error
    );
    assert!(after.pending.is_empty());
    let owner = own(&b, &dir, "restart");
    // The lost session's error stays visible until the new start claims
    // its generation.
    tokio::time::timeout(Duration::from_secs(10), async {
        while microvm::workspace::inspect(&dir).unwrap().generation == after.generation {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let s = ready(&dir).await;
    assert_eq!(
        command(&dir, s.generation, "read /workspace/file.txt").await,
        "original\n"
    );
    let r = microvm::workspace::stop(&dir, &request("stop", &dir))
        .await
        .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    assert!(owner.await.unwrap().unwrap().error.is_none());
}
#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn firecracker_vmm_sigkill_keeps_the_head_and_the_next_start_works() {
    vmm_killed(BackendId::Firecracker).await;
}
#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn libkrun_vmm_sigkill_keeps_the_head_and_the_next_start_works() {
    vmm_killed(BackendId::Libkrun).await;
}

async fn full_upper(id: BackendId) {
    const MIB: u64 = 64;
    let t = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(t.path()).unwrap();
    let b = Arc::new(backend(&root, id).await);
    let mut creation = input(&root);
    creation.profile.session.disk_mib = Some(MIB);
    let dir = create_at(&root, &b, creation).await;
    let owner = own(&b, &dir, "start");
    let s = ready(&dir).await;
    let session = dir.join("sessions").join(s.generation.to_string());
    let filled = command(&dir, s.generation, "fill /workspace/big").await;
    let bytes: u64 = filled
        .strip_prefix("enospc ")
        .unwrap_or_else(|| panic!("upper did not fill: {filled:?}"))
        .trim()
        .parse()
        .unwrap();
    assert!(bytes > 0 && bytes < MIB << 20, "{bytes}");
    // The session recovers by freeing space, without restarting.
    assert_eq!(
        command(&dir, s.generation, "remove /workspace/big").await,
        "ok\n"
    );
    assert_eq!(
        command(&dir, s.generation, "write /workspace/after.txt recovered").await,
        "ok\n"
    );
    let r = microvm::workspace::stop(&dir, &request("stop", &dir))
        .await
        .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    assert!(owner.await.unwrap().unwrap().error.is_none());
    // The host file never grew past the requested capacity; kept, it is
    // shrunk to what it holds.
    let len = std::fs::metadata(session.join("upper.ext4")).unwrap().len();
    assert!(len > 0 && len <= MIB << 20, "{len}");
    let owner = own(&b, &dir, "restart");
    let s = ready(&dir).await;
    assert_eq!(
        command(&dir, s.generation, "read /workspace/after.txt").await,
        "recovered\n"
    );
    assert_eq!(
        command(&dir, s.generation, "read /workspace/big").await,
        "error NotFound\n"
    );
    let r = microvm::workspace::stop(&dir, &request("stop2", &dir))
        .await
        .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    assert!(owner.await.unwrap().unwrap().error.is_none());
}
#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn firecracker_full_upper_is_recovered_inside_the_session() {
    full_upper(BackendId::Firecracker).await;
}
#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn libkrun_full_upper_is_recovered_inside_the_session() {
    full_upper(BackendId::Libkrun).await;
}

/// Four read-only layers given anew to every session: the session takes
/// image, job drive, the four, the head and its upper (eight drives); the
/// check-in merge, with none of them in the state's base, takes five. A
/// file that only such a layer holds and the session deleted is there
/// again in the next session; what the session wrote in the project is
/// kept. Without `base_layers` the merge would need nine drives, which
/// libkrun on x86_64 refuses before the VM starts.
async fn per_session_layers(id: BackendId) {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let b = Arc::new(backend(&root, id).await);
    let layer = |n: usize| {
        let tree = root.join(format!("layer{n}"));
        std::fs::create_dir_all(tree.join(format!("opt/layer{n}"))).unwrap();
        std::fs::write(
            tree.join(format!("opt/layer{n}/file")),
            format!("from-layer-{n}"),
        )
        .unwrap();
        // The session's user may remove what is in it.
        std::fs::set_permissions(
            tree.join(format!("opt/layer{n}")),
            std::os::unix::fs::PermissionsExt::from_mode(0o777),
        )
        .unwrap();
        let file = root.join(format!("layer{n}.sqfs"));
        assert!(
            std::process::Command::new("mksquashfs")
                .arg(&tree)
                .arg(&file)
                .args(["-quiet", "-no-progress", "-all-root"])
                .status()
                .unwrap()
                .success()
        );
        pin(file)
    };
    let layers: Vec<Artifact> = (1..=4).map(layer).collect();
    for base in [Some(0), None] {
        let at = root.join(format!("base-{base:?}"));
        std::fs::create_dir(&at).unwrap();
        let mut creation = input(&at);
        if let Root::Image { layers: l, .. } = &mut creation.profile.session.root {
            *l = layers.clone();
        }
        creation.profile.base_layers = base;
        let dir = create_at(&at, &b, creation).await;
        let owner = own(&b, &dir, "start1");
        let s = ready(&dir).await;
        assert_eq!(
            command(&dir, s.generation, "read /opt/layer1/file").await,
            "from-layer-1\n"
        );
        assert_eq!(
            command(&dir, s.generation, "remove /opt/layer1/file").await,
            "ok\n"
        );
        assert_eq!(
            command(&dir, s.generation, "write /workspace/kept.txt yes").await,
            "ok\n"
        );
        let r = microvm::workspace::stop(&dir, &request("stop1", &dir))
            .await
            .unwrap();
        let _ = owner.await;
        let nine = microvm::backend::Backend::capabilities(&*b)
            .max_drives
            .is_some_and(|max| max < 9);
        if base.is_none() && nine {
            let error = r.error.unwrap_or_default();
            assert!(error.contains("9 block devices"), "{error}");
            continue;
        }
        assert!(r.error.is_none(), "{r:?}");
        let owner = own(&b, &dir, "start2");
        let s = ready(&dir).await;
        let read = command(&dir, s.generation, "read /opt/layer1/file").await;
        if base.is_some() {
            assert_eq!(
                read, "from-layer-1\n",
                "a per-session layer's file comes back"
            );
        } else {
            assert!(
                read.starts_with("error"),
                "a deletion against the base is kept: {read}"
            );
        }
        assert_eq!(
            command(&dir, s.generation, "read /workspace/kept.txt").await,
            "yes\n"
        );
        let r = microvm::workspace::stop(&dir, &request("stop2", &dir))
            .await
            .unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let _ = owner.await;
    }
}
#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn libkrun_merge_leaves_per_session_layers_out() {
    per_session_layers(BackendId::Libkrun).await;
}
#[tokio::test]
#[ignore = "needs KVM and pinned guest/backend artifacts"]
async fn firecracker_merge_leaves_per_session_layers_out() {
    per_session_layers(BackendId::Firecracker).await;
}
