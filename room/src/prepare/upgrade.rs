//! A copy prepared by room 0.5.0, frozen as it lay in a service's registry
//! (`tests/golden/upgrade-0.5.0`, whose README says how it was made): the
//! room of today loads it, names what it needs from outside, starts it with
//! a grant, stops it and captures it. These files are never regenerated: a
//! change that breaks this test breaks every copy prepared before it.
use super::{lifecycle, pins, session, standin::StandIn};
use crate::prepare::{Pin, Session};
use microvm::spec::{Egress, Root, RunKind};
use microvm::workspace::{Phase, Request};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

const COPY: &str = "state/environments/registry/workspaces/7e3b5c0a9d2f4e6b8a1c3d5e7f9b0a2c";
const RUNTIME: &str =
    "state/runtime/42269ec7bdc858cee9133034c9627655fb494a91681229de0ed460e4c47d04e8";
/// The records name their paths below this root; a test puts them below its own.
const ROOT: &str = "/fixture";

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/upgrade-0.5.0")
}

/// The frozen copy below a directory of the test's own, with the records'
/// paths moved there.
fn fixture() -> (tempfile::TempDir, PathBuf) {
    let real = fs::canonicalize(std::env::temp_dir()).unwrap();
    let t = tempfile::tempdir_in(real).unwrap();
    copy(&golden().join("state"), &t.path().join("state"));
    let copy = t.path().join(COPY);
    // Git keeps neither empty directories nor their modes; a workspace
    // keeps these, private.
    for empty in ["workspace/sessions", "workspace/captures"] {
        fs::create_dir(copy.join(empty)).unwrap();
    }
    for private in [
        "",
        "workspace",
        "workspace/states",
        "workspace/sessions",
        "workspace/captures",
    ] {
        fs::set_permissions(copy.join(private), fs::Permissions::from_mode(0o700)).unwrap();
    }
    for record in ["prepared.json", "workspace/workspace.json"] {
        let path = copy.join(record);
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replace(ROOT, t.path().to_str().unwrap())).unwrap();
    }
    (t, copy)
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn req(id: &str, expected_revision: u64) -> Request {
    Request {
        id: id.into(),
        expected_revision,
    }
}

#[test]
fn the_records_load_and_write_back_unchanged() {
    let (_t, copy) = fixture();
    let text = fs::read(copy.join("prepared.json")).unwrap();
    let prepared = lifecycle::load(&copy).unwrap();
    assert_eq!(prepared.format, "room-environment-prepared/1");
    assert_eq!(
        serde_json::to_value(&prepared).unwrap(),
        serde_json::from_slice::<serde_json::Value>(&text).unwrap()
    );
    // The grant of the day it was prepared stays in the record; since 0.5.0
    // it is not frozen into the session, a start brings its own.
    assert!(prepared.config.ways_out.egress.is_some());
    assert!(prepared.creation.profile.session.ways_out.egress.is_none());
    let state = lifecycle::status(&copy).unwrap();
    assert_eq!(state.phase, Phase::Stopped);
    assert_eq!(state.generation, 1);
    assert!(state.head.is_some());
    assert_eq!(
        serde_json::to_value(&state.profile.runtime).unwrap(),
        serde_json::to_value(Some(&prepared.config.runtime)).unwrap()
    );
}

#[test]
fn its_pins_name_the_runtime_it_was_prepared_with() {
    let (t, copy) = fixture();
    let root = t.path();
    let found = pins::pins(&copy).unwrap();
    let runtime = root.join(RUNTIME);
    let pin = |role: &str, path: PathBuf, sha256: Option<&str>| Pin {
        role: role.into(),
        path,
        sha256: sha256.map(str::to_string),
    };
    let prepared = lifecycle::load(&copy).unwrap();
    let setup = &prepared.config.runtime.setup;
    let k = setup.libkrun.as_ref().unwrap();
    let e = setup.e2fsprogs.as_ref().unwrap();
    let m = setup.mksquashfs.as_ref().unwrap();
    let caller = |field: &str| prepared.config.caller[field]["sha256"].as_str().unwrap();
    let mut expected = vec![
        pin(
            "caller.code",
            "/usr/share/code/bin/code".into(),
            Some(caller("code")),
        ),
        pin(
            "caller.extension",
            root.join("home/.vscode/extensions/ms-vscode-remote.remote-ssh-0.128.0"),
            Some(caller("extension")),
        ),
        pin(
            "caller.ide_bundle",
            root.join(
                "state/environments/ide/a717861c07586a53d83b80d742cd3f59b20a6273/runtime.json",
            ),
            Some(caller("ide_bundle")),
        ),
        pin(
            "keygen",
            "/usr/bin/ssh-keygen".into(),
            Some(&prepared.config.keygen.sha256),
        ),
        pin(
            "runtime.e2fsprogs.debugfs",
            runtime.join("bin/debugfs"),
            Some(&e.debugfs.sha256),
        ),
        pin(
            "runtime.e2fsprogs.e2fsck",
            runtime.join("bin/e2fsck"),
            Some(&e.e2fsck.sha256),
        ),
        pin(
            "runtime.e2fsprogs.mke2fs",
            runtime.join("bin/mke2fs"),
            Some(&e.mke2fs.sha256),
        ),
        pin(
            "runtime.e2fsprogs.resize2fs",
            runtime.join("bin/resize2fs"),
            Some(&e.resize2fs.sha256),
        ),
        pin("runtime.libkrun.fence", runtime.join("bin/fence"), None),
        pin(
            "runtime.libkrun.initramfs",
            runtime.join("guest/initramfs.cpio"),
            Some(&k.initramfs.sha256),
        ),
        pin(
            "runtime.libkrun.kernel",
            runtime.join("guest/Image"),
            Some(&k.kernel.sha256),
        ),
        pin(
            "runtime.libkrun.library",
            runtime.join("lib/libkrun.dylib"),
            Some(&k.library.sha256),
        ),
        pin(
            "runtime.libkrun.worker",
            runtime.join("libexec/microvm-krun-worker"),
            Some(&k.worker.sha256),
        ),
        pin(
            "runtime.mksquashfs",
            "/usr/bin/mksquashfs".into(),
            Some(&m.sha256),
        ),
        pin(
            "ssh",
            "/usr/bin/ssh".into(),
            Some(&prepared.config.ssh.sha256),
        ),
    ];
    expected.sort();
    assert_eq!(found, expected);
    // Its runtime stays while it is there; another runtime is not its.
    assert!(pins::names(&found, &runtime));
    assert!(!pins::names(&found, &root.join("state/runtime/0000")));
    assert!(!pins::names(&found, &copy));
    let registry = root.join("state/environments/registry");
    assert_eq!(pins::copies(&registry).unwrap(), vec![copy.clone()]);
    // A copy whose record is gone or unreadable is an error, never "nothing".
    fs::write(copy.join("prepared.json"), "{").unwrap();
    assert!(pins::pins(&copy).is_err());
    assert!(pins::pins(&root.join("missing")).is_err());
}

#[tokio::test]
async fn it_starts_with_todays_grant_stops_and_is_captured() {
    let (_t, copy) = fixture();
    let stand = StandIn::new(&copy.join("project"));
    let before = lifecycle::status(&copy).unwrap();
    let grant = Egress {
        allow: vec!["registry.npmjs.org:443".into()],
        learn: false,
    };
    let start = req("start-2", before.revision);
    session::hand(
        &copy,
        &start.id,
        &Session {
            egress: Some(grant.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let (b, d, r) = (stand.clone(), copy.clone(), start.clone());
    let owner =
        tokio::spawn(async move { lifecycle::own_on(&b, &d, &r, std::future::pending()).await });
    let ready = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let s = lifecycle::status(&copy).unwrap();
            if s.phase == Phase::Ready {
                return s;
            }
            assert!(
                !owner.is_finished(),
                "the owner ended: {:?}",
                s.receipts.get("start-2")
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(ready.generation, 2);
    let spec = stand
        .specs
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.kind == RunKind::Command && !s.ways_in.is_empty())
        .cloned()
        .unwrap();
    // Today's grant, and the shells pointed at its proxy.
    assert_eq!(spec.ways_out.egress, Some(grant));
    let env = spec
        .files
        .iter()
        .find(|f| f.guest_path == session::GUEST_ENV)
        .unwrap();
    let text = fs::read_to_string(&env.artifact.path).unwrap();
    assert!(
        text.contains("export HTTPS_PROXY='http://127.0.0.1:3128'\n"),
        "{text}"
    );
    // Every frozen input it was prepared with still matches its pin; the
    // private host key is left out of the frozen files.
    let mut absent = vec![];
    for file in spec
        .files
        .iter()
        .filter(|f| f.guest_path != session::GUEST_ENV)
    {
        match microvm::hash::sha256_file(&file.artifact.path) {
            Ok(sha256) => assert_eq!(sha256, file.artifact.sha256, "{}", file.guest_path),
            Err(_) => absent.push(file.guest_path.as_str()),
        }
    }
    assert_eq!(absent, ["/job/host-key"]);
    // The frozen image and layers, then the checked-in head.
    let Root::Image { image, layers, .. } = &spec.root else {
        panic!("not an image root");
    };
    assert!(image.path.starts_with(&copy));
    let names: Vec<_> = layers
        .iter()
        .map(|l| l.path.strip_prefix(&copy).unwrap().to_owned())
        .collect();
    let head = before.head.as_ref().unwrap();
    assert_eq!(
        names,
        [
            PathBuf::from("access.sqfs"),
            "editor.sqfs".into(),
            head.path.strip_prefix(&copy).unwrap().to_owned()
        ]
    );
    let stopped = lifecycle::stop(&copy, &req("stop-2", ready.revision))
        .await
        .unwrap();
    assert!(stopped.error.is_none(), "{stopped:?}");
    assert!(owner.await.unwrap().unwrap().error.is_none());
    let after = lifecycle::status(&copy).unwrap();
    assert_eq!(after.phase, Phase::Stopped);
    assert!(after.revision > ready.revision);
    // Checked in by a merge on the same frozen runtime (the stand-in's
    // state is the same text each time, so the head's digest is too).
    assert!(
        stand
            .specs
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.kind == RunKind::Merge)
    );
    assert!(after.head.unwrap().path.is_file());
    // What a baseline freezes: the stopped copy's project.
    let captured = lifecycle::capture_on(&stand, &copy, &req("capture-1", after.revision))
        .await
        .unwrap();
    assert!(captured.error.is_none(), "{captured:?}");
    assert_eq!(
        captured.tree.unwrap().sha256,
        microvm::tree::identify(&copy.join("project"))
            .unwrap()
            .sha256
    );
}

/// A caller whose editor is at `commit`: its layer and its bootstrap line
/// name it.
struct Editor {
    commit: &'static str,
}

impl super::Caller for Editor {
    async fn check(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn files(&self) -> &[&'static str] {
        &[".env", "kai.toml"]
    }
    fn guest_path(&self, _: &mut std::collections::BTreeMap<String, String>) {}
    fn bootstrap(&self) -> anyhow::Result<String> {
        Ok(format!("# editor {}\n", self.commit))
    }
    fn access_files(&self) -> anyhow::Result<Vec<microvm::spec::GuestFile>> {
        Ok(vec![])
    }
    async fn layers(&self, directory: &Path) -> anyhow::Result<Vec<microvm::Artifact>> {
        let path = directory.join("editor.sqfs");
        fs::write(&path, format!("server {}", self.commit)).unwrap();
        super::pin(&path).map(|a| vec![a])
    }
}

/// The golden copy, ready to be given new layers: the private host key the
/// golden files leave out is there (the workspace checks every input's
/// pin), and squashfs layers are packed by a stand-in that needs no
/// `mksquashfs`.
fn relayerable() -> (tempfile::TempDir, PathBuf) {
    let (t, copy) = fixture();
    let key = copy.join("inputs/host-key");
    fs::write(&key, "a test key").unwrap();
    let sha = microvm::hash::sha256_file(&key).unwrap();
    let pack = t.path().join("pack");
    fs::write(&pack, "#!/bin/sh\ntar -cf \"$2\" -C \"$1\" .\n").unwrap();
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o755)).unwrap();
    let prepared = lifecycle::load(&copy).unwrap();
    let old = prepared
        .creation
        .profile
        .session
        .files
        .iter()
        .find(|f| f.guest_path == "/job/host-key")
        .unwrap()
        .artifact
        .sha256
        .clone();
    for record in ["prepared.json", "workspace/workspace.json"] {
        let path = copy.join(record);
        let text = fs::read_to_string(&path).unwrap();
        let text = text.replace(&old, &sha);
        let text = if record == "prepared.json" {
            text.replace("/usr/bin/mksquashfs", pack.to_str().unwrap())
        } else {
            text
        };
        fs::write(&path, text).unwrap();
    }
    (t, copy)
}

/// The configuration as it is now: the editor at `commit`, and an `ssh`
/// that a system update changed (a file of the test's own).
fn current(copy: &Path, commit: &str) -> super::Config {
    let mut config = lifecycle::load(copy).unwrap().config;
    config.caller.insert("editor_commit".into(), commit.into());
    let ssh = copy.parent().unwrap().join(format!("ssh-{commit}"));
    if !ssh.exists() {
        fs::write(&ssh, format!("ssh for {commit}")).unwrap();
    }
    config.ssh = super::pin(&ssh).unwrap();
    // The keygen the copy names is not on this machine; one of the test's own.
    let keygen = copy.parent().unwrap().join("keygen");
    if !keygen.exists() {
        fs::write(&keygen, "keygen").unwrap();
    }
    config.keygen = super::pin(&keygen).unwrap();
    config
}

const NEW: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";

fn layers(prepared: &super::Prepared) -> Vec<microvm::Artifact> {
    match &prepared.creation.profile.session.root {
        Root::Image { layers, .. } => layers.clone(),
        Root::Files { .. } => unreachable!(),
    }
}

#[tokio::test]
async fn new_layers_reach_the_next_start_and_the_record_names_the_new_editor() {
    let (_t, copy) = relayerable();
    let before = lifecycle::status(&copy).unwrap();
    let old = lifecycle::load(&copy).unwrap();
    let modified = |c: &Path| {
        fs::metadata(c.join("prepared.json"))
            .unwrap()
            .modified()
            .unwrap()
    };
    let prepared_at = modified(&copy);
    let editor = Editor { commit: NEW };
    let next = super::relayer(&copy, "relayer-1", &editor, &current(&copy, NEW))
        .await
        .unwrap();
    assert_eq!(next.config.caller["editor_commit"], NEW);
    assert_eq!(modified(&copy), prepared_at);
    // ssh and keygen are the host's now; the rest of the configuration stays.
    let now = current(&copy, NEW);
    assert_eq!(
        (&next.config.ssh, &next.config.keygen),
        (&now.ssh, &now.keygen)
    );
    assert_eq!(
        serde_json::to_value((
            &next.config.machine,
            next.config.session_ms,
            &next.config.ways_out
        ))
        .unwrap(),
        serde_json::to_value((
            &old.config.machine,
            old.config.session_ms,
            &old.config.ways_out
        ))
        .unwrap()
    );
    let staged = copy.join("relayer-relayer-1");
    let names: Vec<_> = layers(&next).iter().map(|l| l.path.clone()).collect();
    assert_eq!(
        names,
        [staged.join("access.sqfs"), staged.join("editor.sqfs")]
    );
    // The definition, image, keys, ports and runtime stay; so does the state.
    assert_eq!(
        serde_json::to_value(&next.definition).unwrap(),
        serde_json::to_value(&old.definition).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&next.config.runtime).unwrap(),
        serde_json::to_value(&old.config.runtime).unwrap()
    );
    let file = |p: &super::Prepared, guest: &str| {
        p.creation
            .profile
            .session
            .files
            .iter()
            .find(|f| f.guest_path == guest)
            .unwrap()
            .artifact
            .clone()
    };
    assert_eq!(file(&next, "/job/host-key"), file(&old, "/job/host-key"));
    let boot = file(&next, "/job/bootstrap.sh");
    assert!(boot.path.starts_with(staged.join("inputs")));
    assert!(fs::read_to_string(&boot.path).unwrap().contains(NEW));
    let after = lifecycle::status(&copy).unwrap();
    assert_eq!(after.head, before.head);
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(
        serde_json::to_value(&after.profile.session).unwrap(),
        serde_json::to_value(&next.creation.profile.session).unwrap()
    );
    // What the copy pinned before in its own directory is gone; its pins
    // still name the runtime it was prepared with.
    assert!(!copy.join("inputs/bootstrap.sh").exists());
    assert!(!copy.join(super::relayer::NEXT).exists());
    let pinned = pins::pins(&copy).unwrap();
    assert!(pinned.iter().any(|p| p.role == "runtime.libkrun.kernel"));
    // Called again under its id, nothing changes.
    let again = super::relayer(&copy, "relayer-1", &editor, &current(&copy, NEW))
        .await
        .unwrap();
    assert_eq!(layers(&again), layers(&next));
    assert_eq!(lifecycle::status(&copy).unwrap().revision, after.revision);
    // The next start runs with them.
    let stand = StandIn::new(&copy.join("project"));
    let start = req("start-2", after.revision);
    session::hand(&copy, &start.id, &Session::default()).unwrap();
    let (b, d, r) = (stand.clone(), copy.clone(), start.clone());
    let owner =
        tokio::spawn(async move { lifecycle::own_on(&b, &d, &r, std::future::pending()).await });
    let ready = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let s = lifecycle::status(&copy).unwrap();
            if s.phase == Phase::Ready {
                return s;
            }
            assert!(!owner.is_finished());
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let spec = stand
        .specs
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.kind == RunKind::Command && !s.ways_in.is_empty())
        .cloned()
        .unwrap();
    let Root::Image { layers: given, .. } = &spec.root else {
        panic!("not an image root");
    };
    assert_eq!(given[..2], layers(&next)[..]);
    assert!(spec.files.iter().any(|f| f.artifact == boot));
    let stopped = lifecycle::stop(&copy, &req("stop-2", ready.revision))
        .await
        .unwrap();
    assert!(stopped.error.is_none(), "{stopped:?}");
    owner.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_relayer_killed_before_the_workspace_committed_is_rolled_back() {
    let (_t, copy) = relayerable();
    let record = fs::read(copy.join("prepared.json")).unwrap();
    let before = lifecycle::status(&copy).unwrap();
    super::relayer::KILL.with(|k| k.set(Some("staged")));
    let killed = super::relayer(
        &copy,
        "relayer-1",
        &Editor { commit: NEW },
        &current(&copy, NEW),
    )
    .await;
    super::relayer::KILL.with(|k| k.set(None));
    assert!(killed.is_err());
    assert!(copy.join(super::relayer::NEXT).exists());
    assert_eq!(
        super::relayer::recover(&copy).unwrap(),
        super::relayer::Recovered::RolledBack("relayer-1".into())
    );
    assert_eq!(fs::read(copy.join("prepared.json")).unwrap(), record);
    assert_eq!(lifecycle::status(&copy).unwrap().revision, before.revision);
    assert!(!copy.join(super::relayer::NEXT).exists());
    assert!(!copy.join("relayer-relayer-1").exists());
    assert_eq!(
        super::relayer::recover(&copy).unwrap(),
        super::relayer::Recovered::Nothing
    );
}

#[tokio::test]
async fn a_relayer_killed_after_the_workspace_committed_is_finished() {
    let (_t, copy) = relayerable();
    super::relayer::KILL.with(|k| k.set(Some("committed")));
    let killed = super::relayer(
        &copy,
        "relayer-1",
        &Editor { commit: NEW },
        &current(&copy, NEW),
    )
    .await;
    super::relayer::KILL.with(|k| k.set(None));
    assert!(killed.is_err());
    // The workspace has the new layers, the record still the old editor.
    let committed = lifecycle::status(&copy).unwrap();
    assert!(committed.receipts.contains_key("relayer-1"));
    assert_ne!(
        lifecycle::load(&copy).unwrap().config.caller["editor_commit"],
        NEW
    );
    assert_eq!(
        super::relayer::recover(&copy).unwrap(),
        super::relayer::Recovered::Finished("relayer-1".into())
    );
    let record = lifecycle::load(&copy).unwrap();
    assert_eq!(record.config.caller["editor_commit"], NEW);
    assert_eq!(
        serde_json::to_value(&committed.profile.session).unwrap(),
        serde_json::to_value(&record.creation.profile.session).unwrap()
    );
    assert!(!copy.join(super::relayer::NEXT).exists());
}

#[tokio::test]
async fn a_copy_never_started_takes_new_layers_into_its_record_alone() {
    let (_t, copy) = relayerable();
    fs::remove_dir_all(copy.join("workspace")).unwrap();
    let next = super::relayer(
        &copy,
        "relayer-1",
        &Editor { commit: NEW },
        &current(&copy, NEW),
    )
    .await
    .unwrap();
    assert_eq!(
        lifecycle::load(&copy).unwrap().config.caller["editor_commit"],
        NEW
    );
    assert!(
        layers(&next)[1]
            .path
            .starts_with(copy.join("relayer-relayer-1"))
    );
    assert!(!copy.join("workspace/workspace.json").exists());
    // Killed before its record was put in place, it is rolled back.
    super::relayer::KILL.with(|k| k.set(Some("committed")));
    let killed = super::relayer(
        &copy,
        "relayer-2",
        &Editor { commit: NEW },
        &current(&copy, "c"),
    )
    .await;
    super::relayer::KILL.with(|k| k.set(None));
    assert!(killed.is_err());
    assert_eq!(
        super::relayer::recover(&copy).unwrap(),
        super::relayer::Recovered::RolledBack("relayer-2".into())
    );
    assert_eq!(
        lifecycle::load(&copy).unwrap().config.caller["editor_commit"],
        NEW
    );
    assert!(copy.join("relayer-relayer-1").exists());
    assert!(!copy.join("relayer-relayer-2").exists());

    // Killed after prepared.json was renamed over the old record but before NEXT
    // was unlinked: recover must report Finished (never RolledBack) and clean up
    // superseded files from the prior relayer.
    super::relayer::KILL.with(|k| k.set(Some("promoted")));
    let killed = super::relayer(
        &copy,
        "relayer-3",
        &Editor { commit: NEW },
        &current(&copy, "d"),
    )
    .await;
    super::relayer::KILL.with(|k| k.set(None));
    assert!(killed.is_err());
    assert_eq!(
        super::relayer::recover(&copy).unwrap(),
        super::relayer::Recovered::Finished("relayer-3".into())
    );
    assert_eq!(
        lifecycle::load(&copy).unwrap().config.caller["editor_commit"],
        "d"
    );
    assert!(!copy.join(super::relayer::NEXT).exists());
    assert!(!copy.join("relayer-relayer-1").exists());
    assert!(copy.join("relayer-relayer-3").exists());
}
