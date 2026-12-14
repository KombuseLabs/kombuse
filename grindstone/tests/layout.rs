//! Groups the synthetic fixture trees from memory, as a caller holding the
//! bytes in a store would, and derives each session: the rows must match the
//! snapshots pinned for the hand-assembled inputs (tests/baseline.rs,
//! tests/codex.rs) and the dataset `scan` writes.

mod common;

use std::fs;
use std::path::Path;

use grindstone::layout::{group, SessionFiles};
use grindstone::{Agent, TranscriptFile};

/// Every file below `root` as (path relative to root, bytes), in no
/// particular order.
fn load_tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, rel_dir: &str, out: &mut Vec<(String, Vec<u8>)>) {
        for e in fs::read_dir(root.join(rel_dir)).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            let rel = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            let abs = root.join(&rel);
            if abs.is_dir() {
                walk(root, &rel, out);
            } else {
                out.push((rel, fs::read(abs).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", &mut out);
    out.reverse(); // grouping must not depend on the order files arrive in
    out
}

fn transcript_files(files: &[(String, Vec<u8>)]) -> Vec<TranscriptFile<'_>> {
    files
        .iter()
        .map(|(path, bytes)| TranscriptFile { path, bytes })
        .collect()
}

#[test]
fn claude_fixture_sessions_derive_as_pinned() {
    let files = load_tree(&common::fixture_root());
    let grouping = group(Agent::ClaudeCode, transcript_files(&files), |f| f.path);
    assert!(grouping.unassigned.is_empty(), "{:?}", grouping.unassigned);
    assert_eq!(grouping.sessions.len(), 3);
    for session in &grouping.sessions {
        let SessionFiles::ClaudeCode(c) = session else {
            panic!("a Claude Code session");
        };
        let out = session.derive(true);
        assert_eq!(out.session_id, c.session_id);
        let json = serde_json::to_string_pretty(&out).unwrap() + "\n";
        common::assert_snapshot(&format!("derive-{}.json", c.session_id), &json);
    }
    // the session with subagents, workflow agents among them
    let SessionFiles::ClaudeCode(a) = &grouping.sessions[0] else {
        unreachable!()
    };
    assert_eq!(a.subagents.len(), 6);
    assert!(a.subagents.iter().all(|s| s.meta.is_some()));
    assert!(a
        .subagents
        .iter()
        .any(|s| s.transcript.path.contains("/subagents/workflows/")));
}

#[test]
fn codex_fixture_rollouts_derive_as_pinned() {
    let files = load_tree(&common::manifest_dir().join("tests/fixtures/codex"));
    let grouping = group(Agent::Codex, transcript_files(&files), |f| f.path);
    assert!(grouping.unassigned.is_empty(), "{:?}", grouping.unassigned);
    assert_eq!(grouping.sessions.len(), 4);
    for session in &grouping.sessions {
        let SessionFiles::Codex(c) = session else {
            panic!("a Codex session");
        };
        let out = session.derive(true);
        if c.transcript.path.ends_with(".zst") {
            compressed_rollout(c.transcript.bytes, &out);
        } else {
            let json = serde_json::to_string_pretty(&out).unwrap() + "\n";
            common::assert_snapshot(&format!("codex-{}.json", out.session_id), &json);
        }
    }
}

/// The archived rollout is zstd-compressed: read like any other with the
/// `zstd` feature, reported as undecodable without it.
fn compressed_rollout(bytes: &[u8], out: &grindstone::SessionOutput) {
    assert!(grindstone::compression::is_zstd(bytes));
    let undecodable = out
        .diagnostics
        .iter()
        .find(|d| d.kind == grindstone::diagnostics::UNDECODABLE);
    if cfg!(feature = "zstd") {
        assert!(undecodable.is_none(), "{undecodable:?}");
        assert_eq!(out.session_id, "0199a6f0-0000-7000-8000-0000000000e1");
        assert!(out.session.is_some() && !out.api_calls.is_empty());
    } else {
        assert_eq!(undecodable.unwrap().severity, "warning");
        assert!(out.session.is_none());
    }
}
