//! `fs`: a root read from disk, on the synthetic fixtures.
#![cfg(feature = "fs")]

use std::path::Path;

use grindstone::fs::{derive_dir, DirOptions};
use grindstone::Agent;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

#[test]
fn claude_root_as_scan_names_it() {
    let root = Path::new(FIXTURES).join("projects");
    let opts = DirOptions {
        include_text: true,
        hash_sources: true,
        ..DirOptions::default()
    };
    let (sessions, report) = derive_dir(&root, Agent::ClaudeCode, &opts).unwrap();
    assert_eq!(report.sessions_read, sessions.len());
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    let a = sessions
        .iter()
        .find(|s| s.output.session_id == "3f1c0a52-0000-4000-8000-00000000000a")
        .expect("session a");
    let main = "-home-dev-synthetic/3f1c0a52-0000-4000-8000-00000000000a.jsonl";
    assert_eq!(a.sources[0].path, main);
    assert!(a.sources[0].sha256.as_ref().is_some_and(|h| h.len() == 64));
    assert!(a
        .output
        .tool_calls
        .iter()
        .all(|t| !t.source.source_path.starts_with('/')));
    assert!(a
        .output
        .tool_calls
        .iter()
        .any(|t| t.source.source_path == main));
    assert!(!a.output.texts.is_empty());

    let only = DirOptions {
        projects: vec!["-elsewhere".into()],
        ..DirOptions::default()
    };
    let (none, report) = derive_dir(&root, Agent::ClaudeCode, &only).unwrap();
    assert!(none.is_empty());
    assert_eq!(report.sessions_filtered, sessions.len());
}

#[test]
fn codex_root_and_unreadable_files() {
    let (sessions, report) = derive_dir(
        &Path::new(FIXTURES).join("codex"),
        Agent::Codex,
        &DirOptions::default(),
    )
    .unwrap();
    assert!(sessions.len() >= 3, "{report:?}");

    let (ag_sessions, ag_report) = derive_dir(
        &Path::new(FIXTURES).join("antigravity"),
        Agent::Antigravity,
        &DirOptions {
            include_text: true,
            hash_sources: true,
            ..DirOptions::default()
        },
    )
    .unwrap();
    assert_eq!(ag_sessions.len(), 2, "{ag_report:?}");
    assert!(ag_report.problems.is_empty(), "{:?}", ag_report.problems);
    let child = ag_sessions
        .iter()
        .find(|s| {
            s.output
                .session
                .as_ref()
                .unwrap()
                .parent_session_id
                .is_some()
        })
        .expect("antigravity child session");
    assert_eq!(child.output.project, "-home-dev-synthetic");

    // A transcript that cannot be read is a problem of its session, not an error.
    let tmp = std::env::temp_dir().join(format!("grindstone-fs-{}", std::process::id()));
    let project = tmp.join("-p");
    std::fs::create_dir_all(&project).unwrap();
    let file = project.join("00000000-0000-4000-8000-000000000001.jsonl");
    std::fs::write(&file, "{}\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (sessions, report) =
            derive_dir(&tmp, Agent::ClaudeCode, &DirOptions::default()).unwrap();
        // Running as root reads it anyway.
        if std::fs::read(&file).is_err() {
            assert!(sessions.is_empty());
            assert_eq!(report.sessions_failed, 1);
            assert_eq!(
                report.problems[0].path,
                "-p/00000000-0000-4000-8000-000000000001.jsonl"
            );
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::fs::remove_dir_all(&tmp).unwrap();
    assert!(derive_dir(&tmp, Agent::ClaudeCode, &DirOptions::default()).is_err());
}
