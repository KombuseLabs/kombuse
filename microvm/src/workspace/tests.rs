use super::*;
use microvm::backend::{Backend, BackendId, Capabilities, Control, Prepared};
use microvm::result::Outcome;
use microvm::{RunDir, RunResult};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;

/// A test's own directory, named by its real path: a tree is not read
/// through a link, and macOS' temporary directory lies behind one (`/var`).
pub(crate) fn temp() -> tempfile::TempDir {
    let real = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    tempfile::tempdir_in(real).unwrap()
}

#[derive(Clone, Default)]
struct Fake {
    no_ready: Arc<AtomicBool>,
    fail_merge: Arc<AtomicBool>,
    /// The layers of every merge run, by their paths.
    merges: Arc<std::sync::Mutex<Vec<Vec<std::path::PathBuf>>>>,
}
struct Run {
    fake: Fake,
    spec: Spec,
}
impl Backend for Fake {
    type Prepared = Run;
    fn id(&self) -> BackendId {
        BackendId::Fake
    }
    fn capabilities(&self) -> Capabilities {
        let mut c = microvm::fake::Fake::capable().capabilities();
        c.incoming_ports = true;
        c.merge_layers = true;
        c
    }
    async fn prepare(&self, spec: Spec, _dir: RunDir) -> microvm::Result<Run> {
        if let (RunKind::Merge, Root::Image { layers, .. }) = (spec.kind, &spec.root) {
            let paths = layers.iter().map(|l| l.path.clone()).collect();
            self.merges.lock().unwrap().push(paths);
        }
        Ok(Run {
            fake: self.clone(),
            spec,
        })
    }
}
impl Prepared for Run {
    async fn run_control(
        self,
        control: Control<impl Future<Output = ()> + Send, impl Future<Output = ()> + Send>,
    ) -> microvm::Result<RunResult> {
        let mut r = RunResult::new(BackendId::Fake, Outcome::Exited);
        r.exit_code = Some(0);
        if self.spec.kind == RunKind::Merge && self.fake.fail_merge.load(Ordering::SeqCst) {
            r.exit_code = Some(1);
            return Ok(r);
        }
        if let Some(port) = self.spec.ways_in.first() {
            let (_socket, listener) = microvm::socket::Socket::bind(&port.from).unwrap();
            let listener = tokio::net::UnixListener::from_std(listener).unwrap();
            let serve = async {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    if !self.fake.no_ready.load(Ordering::SeqCst) {
                        let _ = stream.write_all(b"TEST/1\n").await;
                    }
                }
            };
            tokio::select! {
                () = control.cancel => { r.outcome = Outcome::Cancelled; r.exit_code = None; return Ok(r); }
                () = control.stop => { r.outcome = Outcome::Stopped; r.exit_code = None; }
                () = serve => unreachable!(),
            }
        }
        if let Root::Image {
            keep_upper: Some(path),
            ..
        } = &self.spec.root
        {
            std::fs::write(path, format!("state {:?}", self.spec.kind)).unwrap();
            r.kept_upper = Some(true);
        }
        Ok(r)
    }
}
use std::future::Future;

pub(crate) fn input(temp: &Path) -> Creation {
    let tree = temp.join("project");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("file"), "original").unwrap();
    let mut session = Spec::new(
        microvm::spec::Machine {
            cpus: 1,
            memory_mib: 256,
        },
        Root::Image {
            image: Artifact {
                path: temp.join("image"),
                sha256: "0".repeat(64),
                version: None,
            },
            layers: vec![],
            keep_upper: None,
        },
        vec!["serve".into()],
        "/workspace",
        10_000,
    );
    session.command.home = Home::Root;
    Creation {
        profile: Profile {
            incoming_ports: vec![],
            runtime: None,
            import: session.command.clone(),
            session,
            project_path: "/workspace".into(),
            exclude: vec![],
            readiness: Readiness {
                port: 2222,
                prefix: "TEST/1".into(),
                timeout_ms: 2000,
            },
            maintenance_ms: 1000,
            base_layers: None,
        },
        tree: microvm::tree::identify(&tree).unwrap(),
    }
}
fn req(id: &str, revision: u64) -> Request {
    Request {
        id: id.into(),
        expected_revision: revision,
    }
}
async fn phase(dir: &Path, phase: Phase) -> Snapshot {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let s = inspect(dir).unwrap();
            if s.phase == phase {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn start_stop_replay_and_two_generations_preserve_a_head() {
    let t = temp();
    let dir = t.path().join("workspace");
    let backend = Fake::default();
    let creation = input(t.path());
    let created = create(
        &backend,
        &dir,
        creation.clone(),
        &req("create", 0),
        std::future::pending(),
    )
    .await
    .unwrap();
    assert!(created.error.is_none());
    assert_eq!(
        create(
            &backend,
            &dir,
            creation,
            &req("create", 0),
            std::future::pending()
        )
        .await
        .unwrap(),
        created
    );
    for n in 1..=2 {
        let start = req(&format!("start{n}"), inspect(&dir).unwrap().revision);
        let (b, d, request) = (backend.clone(), dir.clone(), start.clone());
        let owner =
            tokio::spawn(async move { own(&b, &d, &request, std::future::pending()).await });
        let ready = phase(&dir, Phase::Ready).await;
        assert_eq!(ready.generation, n);
        assert!(reconcile(&dir, &req("steal", ready.revision)).is_err());
        assert!(stop(&dir, &req("stale", 0)).await.is_err());
        let request = req(&format!("stop{n}"), ready.revision);
        let stopped = stop(&dir, &request).await.unwrap();
        assert!(stopped.error.is_none(), "{stopped:?}");
        assert_eq!(stopped.phase, Phase::Stopped);
        assert_eq!(stop(&dir, &request).await.unwrap(), stopped);
        assert!(owner.await.unwrap().unwrap().error.is_none());
        assert!(inspect(&dir).unwrap().head.unwrap().path.is_file());
    }
}

#[tokio::test]
async fn the_merge_reads_only_the_states_base_layers() {
    for (base, kept) in [(None, 2), (Some(1), 1), (Some(0), 0)] {
        let t = temp();
        let dir = t.path().join("workspace");
        let backend = Fake::default();
        let mut creation = input(t.path());
        let layer = |name: &str| Artifact {
            path: t.path().join(name),
            sha256: "0".repeat(64),
            version: None,
        };
        if let Root::Image { layers, .. } = &mut creation.profile.session.root {
            *layers = vec![layer("base"), layer("editor")];
        }
        creation.profile.base_layers = base;
        let r = create(
            &backend,
            &dir,
            creation,
            &req("create", 0),
            std::future::pending(),
        )
        .await
        .unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let start = req("start", inspect(&dir).unwrap().revision);
        let (b, d) = (backend.clone(), dir.clone());
        let owner = tokio::spawn(async move { own(&b, &d, &start, std::future::pending()).await });
        let ready = phase(&dir, Phase::Ready).await;
        let stopped = stop(&dir, &req("stop", ready.revision)).await.unwrap();
        assert!(stopped.error.is_none(), "{stopped:?}");
        assert!(owner.await.unwrap().unwrap().error.is_none());
        let merges = backend.merges.lock().unwrap().clone();
        let merge = merges.last().expect("a check-in merge");
        // The base layers kept, then the head and the session's upper.
        let names: Vec<_> = merge[..kept]
            .iter()
            .map(|p| p.file_name().unwrap().to_owned())
            .collect();
        let expected: Vec<std::ffi::OsString> =
            ["base", "editor"][..kept].iter().map(Into::into).collect();
        assert_eq!(names, expected, "base_layers {base:?}");
        assert_eq!(merge.len(), kept + 2, "base_layers {base:?}");
    }
}

#[tokio::test]
async fn a_base_beyond_the_sessions_layers_is_refused() {
    let t = temp();
    let mut creation = input(t.path());
    creation.profile.base_layers = Some(1);
    let refused = creation.profile.validate().unwrap_err();
    assert!(
        format!("{refused:#}").contains("base_layers is 1"),
        "{refused:#}"
    );
}

#[tokio::test]
async fn pending_setup_stop_and_merge_failure_never_replace_head() {
    for before_ready in [true, false] {
        let t = temp();
        let dir = t.path().join("workspace");
        let backend = Fake::default();
        create(
            &backend,
            &dir,
            input(t.path()),
            &req("create", 0),
            std::future::pending(),
        )
        .await
        .unwrap();
        let before = inspect(&dir).unwrap();
        backend.no_ready.store(before_ready, Ordering::SeqCst);
        backend.fail_merge.store(!before_ready, Ordering::SeqCst);
        let (b, d) = (backend.clone(), dir.clone());
        let revision = before.revision;
        let owner = tokio::spawn(async move {
            own(&b, &d, &req("start", revision), std::future::pending()).await
        });
        let current = phase(
            &dir,
            if before_ready {
                Phase::Starting
            } else {
                Phase::Ready
            },
        )
        .await;
        // The owner binds control before backend preparation; wait for the socket.
        while !dir.join("control.sock").exists() {
            tokio::task::yield_now().await;
        }
        let stopped = stop(&dir, &req("stop", current.revision)).await.unwrap();
        assert!(stopped.error.is_some());
        let started = owner.await.unwrap().unwrap();
        assert_eq!(started.error.is_some(), before_ready);
        assert_eq!(inspect(&dir).unwrap().head, before.head);
    }
}

#[tokio::test]
async fn lost_admission_is_reconciled_and_published_receipts_replay() {
    let t = temp();
    let dir = t.path().join("workspace");
    let backend = Fake::default();
    create(
        &backend,
        &dir,
        input(t.path()),
        &req("create", 0),
        std::future::pending(),
    )
    .await
    .unwrap();
    let before = inspect(&dir).unwrap();
    store::update(&dir, before.generation, |s| {
        s.phase = Phase::Starting;
        s.admit("start", &req("lost", before.revision));
        Ok(())
    })
    .unwrap();
    std::fs::write(dir.join("states/orphan.ext4"), "uncommitted").unwrap();
    std::fs::write(dir.join(".snapshot-orphan"), "incomplete").unwrap();
    let request = req("recover", inspect(&dir).unwrap().revision);
    let r = reconcile(&dir, &request).unwrap();
    let after = inspect(&dir).unwrap();
    assert_eq!(after.head, before.head);
    assert!(after.receipts["lost"].error.is_some());
    assert!(!dir.join("states/orphan.ext4").exists());
    assert_eq!(reconcile(&dir, &request).unwrap(), r);
    assert!(store::update(&dir, before.generation, |_| Ok(())).is_err());
    let del = req("delete", after.revision);
    let deleted = delete(&dir, &del).unwrap();
    assert_eq!(delete(&dir, &del).unwrap(), deleted);
    assert!(inspect(&dir).unwrap().head.is_none());
}

#[tokio::test]
async fn readiness_timeout_and_cancellation_keep_the_previous_state() {
    for cancel_ready in [false, true] {
        let t = temp();
        let dir = t.path().join("workspace");
        let backend = Fake::default();
        let mut creation = input(t.path());
        creation.profile.readiness.timeout_ms = 100;
        create(
            &backend,
            &dir,
            creation,
            &req("create", 0),
            std::future::pending(),
        )
        .await
        .unwrap();
        let before = inspect(&dir).unwrap();
        backend.no_ready.store(!cancel_ready, Ordering::SeqCst);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let (b, d) = (backend.clone(), dir.clone());
        let revision = before.revision;
        let owner = tokio::spawn(async move {
            own(&b, &d, &req("start", revision), async {
                let _ = rx.await;
            })
            .await
        });
        if cancel_ready {
            phase(&dir, Phase::Ready).await;
            tx.send(()).unwrap();
        }
        let receipt = owner.await.unwrap().unwrap();
        assert_eq!(receipt.error.is_none(), cancel_ready);
        let after = inspect(&dir).unwrap();
        assert_eq!(after.head, before.head);
        assert_eq!(after.phase, Phase::Stopped);
        assert!(after.error.is_some());
    }
}

async fn created(t: &Path, backend: &Fake) -> std::path::PathBuf {
    let dir = t.join("workspace");
    let r = create(
        backend,
        &dir,
        input(t),
        &req("create", 0),
        std::future::pending(),
    )
    .await
    .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    dir
}
fn other_input(t: &Path, name: &str) -> Creation {
    let d = t.join(name);
    std::fs::create_dir(&d).unwrap();
    input(&d)
}
fn listing(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut names: Vec<_> = std::fs::read_dir(dir.join("states"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_corrupt_or_linked_snapshot_refuses_every_operation_and_changes_nothing() {
    let t = temp();
    let backend = Fake::default();
    let dir = created(t.path(), &backend).await;
    let before = inspect(&dir).unwrap();
    let path = dir.join("workspace.json");
    let saved = std::fs::read(&path).unwrap();
    let states = listing(&dir);
    let copy = t.path().join("copy.json");
    std::fs::write(&copy, &saved).unwrap();
    for damage in ["truncated", "foreign-format", "link"] {
        std::fs::remove_file(&path).unwrap();
        match damage {
            "truncated" => std::fs::write(&path, &saved[..saved.len() / 2]).unwrap(),
            "foreign-format" => std::fs::write(
                &path,
                String::from_utf8(saved.clone())
                    .unwrap()
                    .replace(crate::workspace::FORMAT, "microvm-workspace/9"),
            )
            .unwrap(),
            _ => std::os::unix::fs::symlink(&copy, &path).unwrap(),
        }
        let damaged = std::fs::symlink_metadata(&path).unwrap();
        let r = before.revision;
        assert!(inspect(&dir).is_err(), "{damage}");
        assert!(
            own(&backend, &dir, &req("start", r), std::future::pending())
                .await
                .is_err(),
            "{damage}"
        );
        assert!(stop(&dir, &req("stop", r)).await.is_err(), "{damage}");
        assert!(reconcile(&dir, &req("reconcile", r)).is_err(), "{damage}");
        assert!(delete(&dir, &req("delete", r)).is_err(), "{damage}");
        assert!(
            capture(&backend, &dir, &req("capture", r)).await.is_err(),
            "{damage}"
        );
        assert!(
            create(
                &backend,
                &dir,
                other_input(t.path(), damage),
                &req("create", 0),
                std::future::pending()
            )
            .await
            .is_err(),
            "{damage}"
        );
        // Nothing replaced the damaged record or removed a state.
        let after = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            (after.ino(), after.mtime()),
            (damaged.ino(), damaged.mtime())
        );
        assert_eq!(listing(&dir), states, "{damage}");
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, &saved).unwrap();
    let restored = inspect(&dir).unwrap();
    assert_eq!(
        (restored.revision, restored.head),
        (before.revision, before.head)
    );
}

#[tokio::test]
async fn delete_needs_a_stopped_unowned_workspace_and_a_tombstone_refuses_work() {
    let t = temp();
    let backend = Fake::default();
    let dir = created(t.path(), &backend).await;
    let start = req("start", inspect(&dir).unwrap().revision);
    let (b, d, r) = (backend.clone(), dir.clone(), start.clone());
    let owner = tokio::spawn(async move { own(&b, &d, &r, std::future::pending()).await });
    let ready = phase(&dir, Phase::Ready).await;
    // A live owner holds its lock: refused, and the session keeps running.
    assert!(delete(&dir, &req("delete-ready", ready.revision)).is_err());
    assert_eq!(inspect(&dir).unwrap().phase, Phase::Ready);
    stop(&dir, &req("stop", ready.revision)).await.unwrap();
    owner.await.unwrap().unwrap();
    // A session whose owner was lost is not stopped until reconciled.
    let s = inspect(&dir).unwrap();
    store::update(&dir, s.generation, |s| {
        s.phase = Phase::Ready;
        Ok(())
    })
    .unwrap();
    let lost = inspect(&dir).unwrap();
    assert!(delete(&dir, &req("delete-lost", lost.revision)).is_err());
    assert_eq!(inspect(&dir).unwrap().revision, lost.revision);
    reconcile(&dir, &req("reconcile", lost.revision)).unwrap();
    let stopped = inspect(&dir).unwrap();
    let del = req("delete", stopped.revision);
    let deleted = delete(&dir, &del).unwrap();
    assert_eq!(deleted.phase, Phase::Deleted);
    let gone = inspect(&dir).unwrap();
    assert!(gone.head.is_none() && listing(&dir).is_empty());
    let r = gone.revision;
    assert!(
        own(
            &backend,
            &dir,
            &req("start-again", r),
            std::future::pending()
        )
        .await
        .is_err()
    );
    assert!(capture(&backend, &dir, &req("capture", r)).await.is_err());
    assert!(reconcile(&dir, &req("reconcile-again", r)).is_err());
    assert!(delete(&dir, &req("delete-again", r)).is_err());
    // Replay history outlives the tombstone.
    assert_eq!(delete(&dir, &del).unwrap(), deleted);
    assert!(
        own(&backend, &dir, &start, std::future::pending())
            .await
            .unwrap()
            .error
            .is_none()
    );
    assert_eq!(inspect(&dir).unwrap().revision, r);
}

#[tokio::test]
async fn receipts_replay_from_disk_after_a_restart_without_acting_again() {
    let t = temp();
    let backend = Fake::default();
    let dir = created(t.path(), &backend).await;
    let start = req("start", inspect(&dir).unwrap().revision);
    let (b, d, r) = (backend.clone(), dir.clone(), start.clone());
    let owner = tokio::spawn(async move { own(&b, &d, &r, std::future::pending()).await });
    let ready = phase(&dir, Phase::Ready).await;
    let stop_request = req("stop", ready.revision);
    let stopped = stop(&dir, &stop_request).await.unwrap();
    let started = owner.await.unwrap().unwrap();
    let capture_request = req("capture", inspect(&dir).unwrap().revision);
    let captured = capture(&backend, &dir, &capture_request).await;
    // The fake backend exports no tree: the receipt carries the failure.
    let captured = captured.unwrap();
    assert!(captured.error.is_some());
    let settled = inspect(&dir).unwrap();
    // Everything below reads only the published snapshot, as a new process
    // does after a restart: no session starts, nothing is published.
    let fresh = Fake::default();
    fresh.fail_merge.store(true, Ordering::SeqCst);
    assert!(
        create(
            &fresh,
            &dir,
            other_input(t.path(), "again"),
            &req("create", 0),
            std::future::pending()
        )
        .await
        .is_err(),
        "different creation input is refused, not replayed"
    );
    assert_eq!(
        own(&fresh, &dir, &start, std::future::pending())
            .await
            .unwrap(),
        started
    );
    assert_eq!(stop(&dir, &stop_request).await.unwrap(), stopped);
    assert_eq!(
        capture(&fresh, &dir, &capture_request).await.unwrap(),
        captured
    );
    // The same id with another revision is a different request.
    assert!(
        stop(&dir, &req("stop", stop_request.expected_revision + 1))
            .await
            .is_err()
    );
    let after = inspect(&dir).unwrap();
    assert_eq!(
        (after.revision, after.generation, after.phase, after.head),
        (
            settled.revision,
            settled.generation,
            Phase::Stopped,
            settled.head
        )
    );
}

#[test]
fn session_inputs_join_the_spec_and_never_shadow_the_profiles() {
    use microvm::spec::{GuestFile, Port, PortIn, PortTarget};
    let t = temp();
    let base = input(t.path()).profile.session;
    let mut spec = base.clone();
    let file = |path: &str| GuestFile {
        guest_path: path.into(),
        artifact: Artifact {
            path: "/fixture/model.env".into(),
            version: None,
            sha256: "a".repeat(64),
        },
    };
    let session = Session {
        ports: vec![Port {
            guest: 8787,
            to: PortTarget::Tcp("127.0.0.1:41000".into()),
        }],
        files: vec![file("/job/session-env.sh")],
        egress: None,
        owner: Some(microvm::spec::Owner::new("room", "workspace", "w-1")),
    };
    session.apply(&mut spec).unwrap();
    assert_eq!(spec.ways_out.ports.len(), 1);
    assert_eq!(
        spec.owner, session.owner,
        "the session names the machine's owner"
    );
    assert!(
        spec.files
            .iter()
            .any(|f| f.guest_path == "/job/session-env.sh")
    );
    // Again: the same port and path are the spec's now.
    let err = session.clone().apply(&mut spec).unwrap_err().to_string();
    assert!(err.contains("8787"), "{err}");
    let mut spec = base.clone();
    spec.ways_in.push(PortIn {
        guest: 8787,
        from: "/fixture/in.sock".into(),
    });
    assert!(session.apply(&mut spec).is_err());
    let only_file = Session {
        files: vec![file("/job/a"), file("/job/a")],
        ..Session::default()
    };
    let mut spec = base;
    assert!(only_file.apply(&mut spec).is_err());
}

#[test]
fn a_session_egress_takes_the_place_of_the_profiles() {
    use microvm::spec::{EGRESS_PORT, Egress, Port, PortTarget};
    let t = temp();
    let mut base = input(t.path()).profile.session;
    let plain = base.clone();
    let granted = Egress {
        allow: vec!["example.com:443".into()],
        learn: false,
    };
    let session = Session {
        egress: Some(granted.clone()),
        ..Session::default()
    };
    let mut spec = base.clone();
    session.apply(&mut spec).unwrap();
    assert_eq!(spec.ways_out.egress, Some(granted.clone()));
    spec.validate().unwrap();
    // A profile's own egress is replaced, not merged.
    base.ways_out.egress = Some(Egress {
        allow: vec!["other.org:443".into()],
        learn: false,
    });
    let mut spec = base.clone();
    session.apply(&mut spec).unwrap();
    assert_eq!(spec.ways_out.egress, Some(granted.clone()));
    // None leaves the profile's.
    let mut spec = base.clone();
    Session::default().apply(&mut spec).unwrap();
    assert_eq!(spec.ways_out.egress, base.ways_out.egress);
    // The egress's guest port is not a session port's.
    let both = Session {
        ports: vec![Port {
            guest: EGRESS_PORT,
            to: PortTarget::Tcp("127.0.0.1:41000".into()),
        }],
        egress: Some(granted),
        ..Session::default()
    };
    let mut spec = plain;
    both.apply(&mut spec).unwrap();
    assert!(spec.validate().is_err());
}

#[tokio::test]
async fn relayer_gives_a_stopped_workspace_new_layers_and_files_above_its_base() {
    use microvm::spec::GuestFile;
    let t = temp();
    let dir = t.path().join("workspace");
    let backend = Fake::default();
    let pinned = |name: &str, text: &str| {
        let path = t.path().join(name);
        std::fs::write(&path, text).unwrap();
        Artifact {
            sha256: microvm::hash::sha256_file(&path).unwrap(),
            path,
            version: None,
        }
    };
    let (base, old) = (pinned("base", "base"), pinned("editor-1", "editor 1"));
    let mut creation = input(t.path());
    if let Root::Image { layers, .. } = &mut creation.profile.session.root {
        *layers = vec![base.clone(), old.clone()];
    }
    creation.profile.base_layers = Some(1);
    let script = |a: Artifact| GuestFile {
        guest_path: "/job/bootstrap.sh".into(),
        artifact: a,
    };
    creation.profile.session.files = vec![script(pinned("boot-1", "commit 1"))];
    let r = create(
        &backend,
        &dir,
        creation,
        &req("create", 0),
        std::future::pending(),
    )
    .await
    .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    let start = req("start", inspect(&dir).unwrap().revision);
    let (b, d) = (backend.clone(), dir.clone());
    let owner = tokio::spawn(async move { own(&b, &d, &start, std::future::pending()).await });
    let ready = phase(&dir, Phase::Ready).await;
    let new = pinned("editor-2", "editor 2");
    let files = vec![script(pinned("boot-2", "commit 2"))];
    // Refused while a session runs; nothing changes.
    let busy = req("relayer-busy", ready.revision);
    assert!(relayer(&dir, &busy, vec![base.clone(), new.clone()], files.clone()).is_err());
    assert_eq!(inspect(&dir).unwrap().revision, ready.revision);
    stop(&dir, &req("stop", ready.revision)).await.unwrap();
    owner.await.unwrap().unwrap();
    let stopped = inspect(&dir).unwrap();
    let at = |id: &str| req(id, stopped.revision);
    // The base the state is kept against cannot change, a pin must hold,
    // and the profile's limits still apply.
    let other = pinned("other-base", "other");
    assert!(relayer(&dir, &at("r1"), vec![other, new.clone()], files.clone()).is_err());
    assert!(relayer(&dir, &at("r2"), vec![], files.clone()).is_err());
    let mut wrong = new.clone();
    wrong.sha256 = "0".repeat(64);
    assert!(relayer(&dir, &at("r3"), vec![base.clone(), wrong], files.clone()).is_err());
    let seven = vec![base.clone(); 7];
    assert!(relayer(&dir, &at("r4"), seven, files.clone()).is_err());
    assert!(
        relayer(
            &dir,
            &req("stale", stopped.revision - 1),
            vec![base.clone()],
            vec![]
        )
        .is_err()
    );
    assert_eq!(inspect(&dir).unwrap().revision, stopped.revision);
    let request = at("relayer");
    let done = relayer(
        &dir,
        &request,
        vec![base.clone(), new.clone()],
        files.clone(),
    )
    .unwrap();
    assert!(done.error.is_none() && done.action == "relayer");
    let after = inspect(&dir).unwrap();
    assert_eq!(after.revision, stopped.revision + 1);
    assert_eq!(
        (after.head.clone(), after.generation),
        (stopped.head, stopped.generation)
    );
    assert!(
        matches!(&after.profile.session.root, Root::Image { layers, .. } if *layers == [base.clone(), new.clone()])
    );
    assert_eq!(after.profile.session.files, files);
    assert_eq!(after.creation_sha256, stopped.creation_sha256);
    // Replayed, and the next session starts and checks in with it.
    assert_eq!(relayer(&dir, &request, vec![], vec![]).unwrap(), done);
    let start = req("start-2", after.revision);
    let (b, d) = (backend.clone(), dir.clone());
    let owner = tokio::spawn(async move { own(&b, &d, &start, std::future::pending()).await });
    let ready = phase(&dir, Phase::Ready).await;
    assert!(
        stop(&dir, &req("stop-2", ready.revision))
            .await
            .unwrap()
            .error
            .is_none()
    );
    assert!(owner.await.unwrap().unwrap().error.is_none());
}

#[tokio::test]
async fn a_stalled_control_peer_does_not_delay_a_genuine_stop() {
    let t = temp();
    let dir = t.path().join("workspace");
    let backend = Fake::default();
    let r = create(
        &backend,
        &dir,
        input(t.path()),
        &req("create", 0),
        std::future::pending(),
    )
    .await
    .unwrap();
    assert!(r.error.is_none(), "{r:?}");
    let start = req("start", inspect(&dir).unwrap().revision);
    let (b, d) = (backend.clone(), dir.clone());
    let owner = tokio::spawn(async move { own(&b, &d, &start, std::future::pending()).await });
    let ready = phase(&dir, Phase::Ready).await;
    // Open a control socket connection that sends nothing (would otherwise hold
    // the event loop for the full 1s receive timeout).
    let short = crate::socket::Short::of(&dir.join("control.sock")).unwrap();
    let _stalled = tokio::net::UnixStream::connect(short.path()).await.unwrap();
    let started = std::time::Instant::now();
    let stopped = stop(&dir, &req("stop", ready.revision)).await.unwrap();
    assert!(stopped.error.is_none(), "{stopped:?}");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(800),
        "stop was delayed by stalled peer: {:?}",
        started.elapsed()
    );
    assert!(owner.await.unwrap().unwrap().error.is_none());
}
