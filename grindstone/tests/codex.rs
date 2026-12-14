//! Pins the Codex adapter on the synthetic rollouts under
//! `tests/fixtures/codex/` (tools/synthetic_fixtures.py). Regenerate after an
//! intended change with `UPDATE_SNAPSHOTS=1 cargo test --release`.

mod common;

use std::fs;
use std::path::PathBuf;

use grindstone::{derive_codex_session, session_batches, CodexInput, TranscriptFile};

fn codex_root() -> PathBuf {
    common::manifest_dir().join("tests/fixtures/codex")
}

/// The plain (uncompressed) rollouts, as root-relative path and bytes.
fn plain_rollouts() -> Vec<(String, Vec<u8>)> {
    let dir = "sessions/2026/08/10";
    let mut files: Vec<(String, Vec<u8>)> = fs::read_dir(codex_root().join(dir))
        .unwrap()
        .map(|e| {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            let rel = format!("{dir}/{name}");
            let bytes = fs::read(codex_root().join(&rel)).unwrap();
            (rel, bytes)
        })
        .collect();
    files.sort();
    files
}

fn derive(rel: &str, bytes: &[u8]) -> grindstone::SessionOutput {
    derive_with(rel, bytes, true)
}

fn derive_with(rel: &str, bytes: &[u8], include_text: bool) -> grindstone::SessionOutput {
    derive_codex_session(&CodexInput {
        transcript: TranscriptFile { path: rel, bytes },
        session_id_hint: "hint-unused",
        include_text,
    })
}

/// Texts and tool inputs (inherited history, text-only records included)
/// are read beside the facts and never change them.
#[test]
fn codex_content_leaves_the_facts_alone() {
    for (rel, bytes) in plain_rollouts() {
        let facts = |mut out: grindstone::SessionOutput| {
            out.texts.clear();
            out.tool_inputs.clear();
            out.file_touches.iter_mut().for_each(|f| f.path = None);
            out.file_reads.iter_mut().for_each(|f| f.path = None);
            serde_json::to_string_pretty(&out).unwrap()
        };
        let without = derive_with(&rel, &bytes, false);
        assert!(without.texts.is_empty() && without.tool_inputs.is_empty());
        assert_eq!(facts(without), facts(derive(&rel, &bytes)), "{rel}");
    }
}

#[test]
fn codex_rows_match_snapshots() {
    for (rel, bytes) in plain_rollouts() {
        let out = derive(&rel, &bytes);
        let json = serde_json::to_string_pretty(&out).unwrap() + "\n";
        common::assert_snapshot(&format!("codex-{}.json", out.session_id), &json);
        let batches = session_batches(&out).unwrap();
        assert_eq!(batches.api_calls.num_rows(), out.api_calls.len());
        assert_eq!(batches.tool_calls.num_rows(), out.tool_calls.len());
        assert_eq!(batches.texts.num_rows(), out.texts.len());
        assert_eq!(batches.tool_inputs.num_rows(), out.tool_inputs.len());
        assert_eq!(batches.file_reads.num_rows(), out.file_reads.len());
    }
}

/// Codex reads files with shell commands: the reads are those of the
/// command items that ended well, in the directory the item names, whether
/// the item reports on an `exec_command` call or ran inside a code-mode
/// script. A command that failed read nothing.
#[test]
fn codex_file_reads_come_from_command_items() {
    let mut reads = Vec::new();
    for (rel, bytes) in plain_rollouts() {
        let out = derive(&rel, &bytes);
        for r in &out.file_reads {
            // a call's read carries the call's time and cycle
            if let Some(call) = out
                .tool_calls
                .iter()
                .find(|t| t.tool_call_id == r.tool_call_id)
            {
                assert_eq!((call.ts, &call.cycle_id), (r.ts, &r.cycle_id));
            }
        }
        reads.extend(common::file_reads(&out));
    }
    assert_eq!(
        reads,
        [
            // exec_command with workdir src/
            "call_r1 sed /home/dev/synthetic/src/lib.rs text 1-80 (input)",
            "call_r1 cat /home/dev/synthetic/docs/fetch.md text 1-$ (input) whole",
            // a command of a code-mode script: no call of its own
            "exec-00000000-0000-4000-8000-000000000004 nl /home/dev/synthetic/src/lib.rs text 10-30 (input)",
        ]
    );
}

/// Rows name the line that defines them, and that line carries their id.
#[test]
fn codex_provenance_points_at_the_defining_line() {
    for (rel, bytes) in plain_rollouts() {
        let out = derive(&rel, &bytes);
        let line = |p: &grindstone::session::Provenance| {
            assert_eq!(p.source_path, rel);
            let text =
                String::from_utf8(bytes[p.byte_start as usize..p.byte_end as usize].to_vec())
                    .unwrap();
            let newlines = bytes[..p.byte_start as usize]
                .iter()
                .filter(|&&b| b == b'\n')
                .count();
            assert_eq!(newlines as i64 + 1, p.source_line);
            text
        };
        for a in &out.api_calls {
            assert!(line(&a.source).contains(&a.request_id), "{}", a.request_id);
        }
        for t in &out.tool_calls {
            assert!(
                line(&t.source).contains(&t.tool_call_id),
                "{}",
                t.tool_call_id
            );
        }
        for c in &out.cycles {
            assert!(line(&c.source).contains(&c.prompt_id), "{}", c.cycle_id);
        }
        for r in &out.file_reads {
            // the command item
            let l = line(&r.source);
            assert!(l.contains(&r.tool_call_id), "{}", r.tool_call_id);
            assert!(l.contains("CommandExecution"), "{}", r.tool_call_id);
        }
        for t in &out.texts {
            let l = line(&t.source);
            assert!(l.contains(&t.event_uuid), "{}", t.event_uuid);
            if let Some(id) = &t.tool_call_id {
                assert!(l.contains(id), "{id}");
            }
        }
        for t in &out.tool_inputs {
            let l = line(&t.source);
            assert!(l.contains(&t.tool_call_id), "{}", t.tool_call_id);
            // JSON values are given as the text the line holds; strings
            // (function arguments, patches) decoded
            match (t.wire, t.input.as_deref()) {
                ("command_execution" | "mcp_tool_call", Some(input)) => {
                    assert!(l.contains(input), "{input}")
                }
                ("file_change", input) => assert!(input.is_none() && !t.paths.is_empty()),
                (_, input) => assert!(input.is_some()),
            }
        }
    }
}

/// An `item_completed` reports how its call ended: a patch that failed is an
/// error, as a failed command is.
#[test]
fn codex_failed_patch_is_a_tool_error() {
    let lines = [
        r#"{"timestamp":"2026-08-10T11:00:00.000Z","type":"session_meta","ordinal":0,"payload":{"id":"s1","cwd":"/w","cli_version":"0.163.0"}}"#,
        r#"{"timestamp":"2026-08-10T11:00:01.000Z","type":"event_msg","ordinal":1,"payload":{"type":"task_started","turn_id":"t1"}}"#,
        r#"{"timestamp":"2026-08-10T11:00:02.000Z","type":"response_item","ordinal":2,"payload":{"type":"custom_tool_call","call_id":"c1","name":"apply_patch","input":"*** Begin Patch\n*** End Patch\n"}}"#,
        r#"{"timestamp":"2026-08-10T11:00:03.000Z","type":"event_msg","ordinal":3,"payload":{"type":"item_completed","turn_id":"t1","item":{"type":"FileChange","id":"c1","status":"failed","changes":{"/w/a.rs":{"type":"update"}}}}}"#,
        r#"{"timestamp":"2026-08-10T11:00:04.000Z","type":"response_item","ordinal":4,"payload":{"type":"custom_tool_call_output","call_id":"c1","output":"failed"}}"#,
    ];
    let bytes = lines.join("\n").into_bytes();
    let out = derive_with("sessions/r.jsonl", &bytes, false);
    assert_eq!(out.tool_calls.len(), 1);
    assert!(out.tool_calls[0].is_error, "failed patch not an error");
}
