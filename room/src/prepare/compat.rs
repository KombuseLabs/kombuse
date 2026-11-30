//! Frozen records of preparation, kept byte for byte since the code came here
//! from kai: the guest scripts and the prepared record. Regenerate a golden
//! file only on purpose, with `ROOM_BLESS=1`.
use super::*;
use std::fs;

fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/prepare/{name}.json"))
}

#[test]
fn guest_bootstrap_scripts_are_frozen() {
    let mut plan = room::definition::Plan {
        image: format!("sample@sha256:{}", "a".repeat(64)),
        name: "Sample Project (Local)".into(),
        ..Default::default()
    };
    plan.post_create_commands = vec![
        room::definition::Command::Shell("echo 'first' && make".into()),
        room::definition::Command::Argv(vec!["cargo".into(), "fetch".into()]),
    ];
    plan.post_start_commands = vec![room::definition::Command::Shell("echo again".into())];
    let resolved = room::definition::Resolved {
        format: "kai-environment-resolved/1".into(),
        support_profile: "kai-devcontainer/1".into(),
        reference: "project:.devcontainer/devcontainer.json".into(),
        source_revision: "c".repeat(64),
        sources: vec![],
        plan,
    };
    let env = BTreeMap::from([
        (
            "PATH".into(),
            "/opt/kai/server/bin/remote-cli:/usr/bin:/bin".into(),
        ),
        ("HOME".into(), "/home/1000".into()),
        ("QUOTED".into(), "it's $HOME".into()),
    ]);
    // The caller's lines kai's editor gives for this commit, as test data.
    let commit = "b".repeat(40);
    let editor = format!(
        "# Server binaries are pinned and read-only; user settings stay in root home.\nmkdir -p /home/1000/.vscode-server/bin\nif [ ! -e /home/1000/.vscode-server/bin/{commit} ]; then\n  ln -s /opt/kai/server /home/1000/.vscode-server/bin/{commit}\nfi\nchown 1000:1000 /home/1000/.vscode-server /home/1000/.vscode-server/bin\n"
    );
    let scripts = crate::prepare::bootstrap::scripts(&resolved, &env, || Ok(editor)).unwrap();
    let actual = serde_json::to_string_pretty(&scripts).unwrap() + "\n";
    if std::env::var_os("ROOM_BLESS").is_some() {
        fs::write(golden("bootstrap-scripts"), actual).unwrap();
        return;
    }
    assert_eq!(
        actual,
        fs::read_to_string(golden("bootstrap-scripts")).unwrap()
    );
}

#[test]
fn prepared_and_import_records_read_and_write_unchanged() {
    // Sanitized from a copy prepared by the qualified libkrun path (paths replaced).
    let text = fs::read(golden("prepared")).unwrap();
    let original: serde_json::Value = serde_json::from_slice(&text).unwrap();
    let prepared: Prepared = serde_json::from_slice(&text).unwrap();
    assert_eq!(prepared.format, "kai-environment-prepared/1");
    assert_eq!(serde_json::to_value(&prepared).unwrap(), original);
    // The caller's fields stay beside the runtime's, untouched.
    assert!(prepared.config.caller.contains_key("editor_commit"));
    let text = fs::read(golden("import")).unwrap();
    let original: serde_json::Value = serde_json::from_slice(&text).unwrap();
    let report: room::import::Report = serde_json::from_slice(&text).unwrap();
    assert_eq!(serde_json::to_value(&report).unwrap(), original);
}

#[test]
fn prepared_records_load_under_either_name() {
    let text = fs::read_to_string(golden("prepared")).unwrap();
    for format in ["kai-environment-prepared/1", "room-environment-prepared/1"] {
        let dir = tempfile::tempdir().unwrap();
        let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
        v["format"] = format.into();
        fs::write(dir.path().join("prepared.json"), v.to_string()).unwrap();
        assert_eq!(crate::prepare::load(dir.path()).unwrap().format, format);
    }
    let dir = tempfile::tempdir().unwrap();
    let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
    v["format"] = "other-prepared/1".into();
    fs::write(dir.path().join("prepared.json"), v.to_string()).unwrap();
    assert!(crate::prepare::load(dir.path()).is_err());
}
