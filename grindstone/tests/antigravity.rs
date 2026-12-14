//! Pins the Antigravity adapter on the synthetic conversations under
//! `tests/fixtures/antigravity/` (tools/synthetic_fixtures.py). Regenerate
//! after an intended change with `UPDATE_SNAPSHOTS=1 cargo test --release`.

mod common;

use std::fs;
use std::path::PathBuf;

use grindstone::layout::{self, SessionFiles};
use grindstone::{session_batches, Agent, TranscriptFile};

fn antigravity_root() -> PathBuf {
    common::manifest_dir().join("tests/fixtures/antigravity")
}

fn collect_files(root: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let p = entry.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else if p.is_file() {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

fn derive_all(include_text: bool) -> Vec<grindstone::SessionOutput> {
    let held = collect_files(&antigravity_root());
    let files = held.iter().map(|(path, bytes)| TranscriptFile {
        path: path.as_str(),
        bytes: bytes.as_slice(),
    });
    let grouping = layout::group(Agent::Antigravity, files, |f| f.path);
    assert_eq!(grouping.sessions.len(), 2);
    grouping
        .sessions
        .iter()
        .map(|s| {
            let cwd = match s {
                SessionFiles::Antigravity(a) if a.parent_session_id.is_none() => {
                    Some("/home/dev/synthetic")
                }
                _ => None,
            };
            s.derive_with_cwd(cwd, include_text)
        })
        .collect()
}

/// Texts and tool inputs are read beside the facts and never change them.
#[test]
fn antigravity_content_leaves_the_facts_alone() {
    let strip = |mut out: grindstone::SessionOutput| {
        out.texts.clear();
        out.tool_inputs.clear();
        out.file_touches.iter_mut().for_each(|f| f.path = None);
        out.file_reads.iter_mut().for_each(|f| f.path = None);
        serde_json::to_string_pretty(&out).unwrap()
    };
    let without = derive_all(false);
    let with = derive_all(true);
    for (a, b) in without.into_iter().zip(with) {
        assert!(a.texts.is_empty() && a.tool_inputs.is_empty());
        assert_eq!(strip(a), strip(b));
    }
}

#[test]
fn antigravity_rows_match_snapshots() {
    for out in derive_all(true) {
        let json = serde_json::to_string_pretty(&out).unwrap() + "\n";
        common::assert_snapshot(&format!("antigravity-{}.json", out.session_id), &json);
        let batches = session_batches(&out).unwrap();
        assert_eq!(batches.api_calls.num_rows(), out.api_calls.len());
        assert_eq!(batches.tool_calls.num_rows(), out.tool_calls.len());
        assert_eq!(batches.file_touches.num_rows(), out.file_touches.len());
        assert_eq!(batches.file_reads.num_rows(), out.file_reads.len());
        assert_eq!(batches.texts.num_rows(), out.texts.len());
        assert_eq!(batches.tool_inputs.num_rows(), out.tool_inputs.len());
    }
}

#[test]
fn antigravity_file_reads_and_persisted_outputs() {
    let outs = derive_all(true);
    let root = &outs[0];
    let sub = &outs[1];
    assert_eq!(root.session.as_ref().unwrap().agent, "antigravity");
    assert_eq!(root.session.as_ref().unwrap().parent_session_id, None);
    assert_eq!(
        sub.session.as_ref().unwrap().parent_session_id.as_deref(),
        Some(root.session_id.as_str())
    );
    assert_eq!(
        sub.session.as_ref().unwrap().cwd.as_deref(),
        Some("/home/dev/synthetic")
    );
    assert_eq!(sub.project, "-home-dev-synthetic");
    assert_eq!(sub.cycles.len(), 1);
    assert_eq!(sub.cycles[0].prompt_kind, "agent");

    // Root reads: read_file (whole) + sed via run_command
    assert_eq!(
        common::file_reads(root),
        [
            "line-2-0 read_file /home/dev/synthetic/src/lib.rs text 1-42 of 42 (result) whole",
            "line-2-1 sed /home/dev/synthetic/src/lib.rs text 1-20 (input)",
        ]
    );
    // Subagent reads: partial read_file with StartLine/EndLine
    assert_eq!(
        common::file_reads(sub),
        ["line-2-0 read_file /home/dev/synthetic/src/main.rs text 1-50 of 120 (result)"]
    );

    // Persisted step output on the truncated run_command
    let cmd_call = root
        .tool_calls
        .iter()
        .find(|t| t.tool_name == "run_command")
        .unwrap();
    assert_eq!(cmd_call.result_source, Some("file"));
    assert_eq!(cmd_call.exit_code, Some(0));
    assert!(root.texts.iter().any(|t| t.kind == "persisted_output"
        && t.tool_call_id.as_deref() == Some(cmd_call.tool_call_id.as_str())));

    // Retry linkage on edit_file after first failed edit_file on same Path
    let edits: Vec<_> = root
        .tool_calls
        .iter()
        .filter(|t| t.tool_name == "edit_file")
        .collect();
    assert_eq!(edits.len(), 2);
    assert!(edits[0].is_error);
    assert!(!edits[1].is_error);
    assert_eq!(
        edits[1].retry_of.as_deref(),
        Some(edits[0].tool_call_id.as_str())
    );
}
