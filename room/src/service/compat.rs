//! Frozen answers and records of the environment service, kept byte for byte
//! since it came here from kai (M0 of that move). A
//! difference here is a behaviour change, not a refactoring; regenerate a
//! golden file only on purpose, with `ROOM_BLESS=1`.
use super::*;

fn golden(name: &str, actual: &Value) {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/service/{name}.json"));
    let text = serde_json::to_string_pretty(actual).unwrap() + "\n";
    if std::env::var_os("ROOM_BLESS").is_some() {
        fs::write(&path, text).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; bless with ROOM_BLESS=1", path.display()));
    assert_eq!(text, expected, "golden {name} changed");
}

/// Replace host-dependent strings (paths, the inode-derived project identity)
/// and the source's device/inode numbers with stable placeholders.
fn portable(value: Value, swaps: &[(String, String)]) -> Value {
    match value {
        Value::String(mut s) => {
            for (from, to) in swaps {
                s = s.replace(from, to);
            }
            Value::String(s)
        }
        Value::Array(a) => Value::Array(a.into_iter().map(|v| portable(v, swaps)).collect()),
        Value::Object(o) => Value::Object(
            o.into_iter()
                .map(|(k, v)| {
                    let k = swaps.iter().fold(k, |k, (from, to)| k.replace(from, to));
                    let v = if k == "device" || k == "inode" {
                        json!(0)
                    } else {
                        portable(v, swaps)
                    };
                    (k, v)
                })
                .collect(),
        ),
        other => other,
    }
}

fn request(n: u8, method: &str, params: Value) -> rpc::Request {
    rpc::Request {
        format: FORMAT.into(),
        request_id: format!("{n:032x}"),
        method: method.into(),
        params,
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
    project: String,
}

fn fixture() -> Fixture {
    let dir = room::test_dir();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let project = dir.path().join("project");
    let files = [
        (
            "global/base/devcontainer.json",
            format!(
                "{{\"name\":\"Base\",\"image\":\"sample@sha256:{}\"}}",
                "a".repeat(64)
            ),
        ),
        (
            "project/.devcontainer/devcontainer.json",
            r#"{"name":"Project","customizations":{"kai":{"version":1,"extends":["global:base"]}}}"#
                .into(),
        ),
        (
            "project/.devcontainer/broken/devcontainer.json",
            "{broken".into(),
        ),
    ];
    for (path, text) in files {
        let p = dir.path().join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    let pin = json!({"path":"/unused","sha256":"a".repeat(64)});
    let runtime = json!({"runtime":{"backend":"libkrun","setup":{"format":"microvm-setup/1"}},"machine":{"cpus":1,"memory_mib":2048},"session_ms":300000,"ide_bundle":pin,"editor_commit":"a".repeat(40),"code":pin,"ssh":pin,"keygen":pin,"extension":{"source":"/unused","sha256":"a".repeat(64)}});
    let config = Config {
        registry: dir.path().join("registry"),
        runtime_dir: dir.path().join("socket"),
        runtime_config: dir.path().join("runtime.json"),
        global: Some(dir.path().join("global")),
        catalog_url: None,
    };
    rpc::persist(&config.runtime_config, &runtime).unwrap();
    let mut store = Store::open(config).unwrap();
    let result = store
        .dispatch(&request(1, "source.register", json!({"path":project})))
        .unwrap();
    let project = result["project_id"].as_str().unwrap().to_owned();
    Fixture {
        dir,
        store,
        project,
    }
}

impl Fixture {
    fn swaps(&self) -> Vec<(String, String)> {
        let mut swaps = vec![
            (
                self.dir.path().to_str().unwrap().to_owned(),
                "<root>".to_owned(),
            ),
            (self.project.clone(), "<project>".to_owned()),
            // The golden view was taken on the qualified machine; the view
            // names the one it runs on.
            (room::platform::host_name(), "Linux x86_64".to_owned()),
        ];
        for reference in [
            "project:.devcontainer/devcontainer.json",
            "project:.devcontainer/broken/devcontainer.json",
            "global:base",
            "builtin:default",
        ] {
            swaps.push((
                id(&self.project, reference).unwrap(),
                format!("<definition {reference}>"),
            ));
        }
        swaps
    }
}

#[test]
fn capabilities_answer_is_frozen() {
    let mut f = fixture();
    let answer = f
        .store
        .dispatch(&request(2, "capabilities.get", json!({})))
        .unwrap();
    golden("service-capabilities", &answer);
}

#[test]
fn view_and_registry_state_are_frozen() {
    let mut f = fixture();
    let entry = id(&f.project, "project:.devcontainer/devcontainer.json").unwrap();
    f.store
        .dispatch(&request(
            3,
            "environment.select",
            json!({"project_id":f.project,"definition_id":entry}),
        ))
        .unwrap();
    let view = f.store.view().unwrap();
    let revision = view["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["definition_id"] == entry)
        .unwrap()["source_revision"]
        .as_str()
        .unwrap()
        .to_owned();
    // Prepared copies in the phases the service never inspects, so no VM is needed:
    // one current, one whose definition changed since, one failed.
    let copy = |phase: &str, source_revision: &str, error: Option<&str>| Workspace {
        project_id: f.project.clone(),
        definition_id: entry.clone(),
        reference: "project:.devcontainer/devcontainer.json".into(),
        source_revision: source_revision.into(),
        name: "Project".into(),
        phase: phase.into(),
        revision: 3,
        generation: 0,
        error: error.map(Into::into),
        job: None,
        deletion_committed: false,
        host: Default::default(),
    };
    let workspaces = [
        ("1".repeat(32), copy("prepared", &revision, None)),
        ("2".repeat(32), copy("prepared", &"b".repeat(64), None)),
        (
            "3".repeat(32),
            copy("failed", &revision, Some("Preparation was interrupted.")),
        ),
    ];
    f.store.state.workspaces.extend(workspaces);
    f.store.save().unwrap();
    let mut swaps = f.swaps();
    // Receipts bind the digest of method and parameters, which name the
    // host-dependent project path and identity; the rule is checked, the value
    // replaced.
    let project_path = f.dir.path().join("project");
    for (method, params) in [
        ("source.register", json!({"path":project_path})),
        (
            "environment.select",
            json!({"project_id":f.project,"definition_id":entry}),
        ),
    ] {
        swaps.push((
            digest(&json!([method, params])).unwrap(),
            format!("<digest {method}>"),
        ));
    }
    let view = f
        .store
        .dispatch(&request(4, "environment.view", json!({})))
        .unwrap();
    golden("service-view", &portable(view, &swaps));
    let state = rpc::read_private(
        &f.store.config.registry.join("state.json"),
        16 * 1024 * 1024,
    )
    .unwrap();
    golden("service-state", &portable(state, &swaps));
}

#[test]
fn prepared_and_import_records_read_and_write_unchanged() {
    // Sanitized from a copy prepared by the qualified libkrun path (paths replaced).
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/service");
    let text = fs::read(golden.join("prepared.json")).unwrap();
    let original: Value = serde_json::from_slice(&text).unwrap();
    let prepared: room::prepare::Prepared = serde_json::from_slice(&text).unwrap();
    assert_eq!(prepared.format, "kai-environment-prepared/1");
    assert_eq!(serde_json::to_value(&prepared).unwrap(), original);
    let text = fs::read(golden.join("import.json")).unwrap();
    let original: Value = serde_json::from_slice(&text).unwrap();
    let report: room::import::Report = serde_json::from_slice(&text).unwrap();
    assert_eq!(serde_json::to_value(&report).unwrap(), original);
}
