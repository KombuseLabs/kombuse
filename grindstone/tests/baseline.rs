//! Pins the derived rows and the written dataset for the synthetic fixtures
//! (tools/synthetic_fixtures.py). Regenerate after an intended change with
//! `UPDATE_SNAPSHOTS=1 cargo test --release` and review the snapshot diff.

mod common;

use std::fs;
use std::path::Path;

use grindstone::session::Provenance;
use grindstone::{
    derive_session, session_batches, SessionInput, SessionOutput, SubagentInput, TranscriptFile,
};

const PROJECT: &str = "-home-dev-synthetic";
const SESSIONS: &[&str] = &[
    "3f1c0a52-0000-4000-8000-00000000000a",
    "3f1c0a52-0000-4000-8000-00000000000b",
    "3f1c0a52-0000-4000-8000-00000000000c",
];

/// (relative path, bytes, meta as (relative path, bytes))
type SubFile = (String, Vec<u8>, Option<(String, Vec<u8>)>);

/// One session group as `scan` reads it: the main transcript plus every
/// subagent transcript below `subagents/`, each with its `.meta.json`, and
/// the files below `tool-results/`.
struct Loaded {
    main_path: String,
    main: Vec<u8>,
    subs: Vec<SubFile>,
    tool_results: Vec<(String, Vec<u8>)>,
}

fn load_session(session_id: &str) -> Loaded {
    fn walk(root: &Path, rel_dir: &str, out: &mut Vec<SubFile>) {
        let Ok(entries) = fs::read_dir(root.join(rel_dir)) else {
            return;
        };
        for e in entries {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            let rel = format!("{rel_dir}/{name}");
            if root.join(&rel).is_dir() {
                walk(root, &rel, out);
            } else if let Some(stem) = name.strip_suffix(".jsonl") {
                let meta_rel = format!("{rel_dir}/{stem}.meta.json");
                let meta = fs::read(root.join(&meta_rel)).ok().map(|b| (meta_rel, b));
                out.push((rel.clone(), fs::read(root.join(&rel)).unwrap(), meta));
            }
        }
    }
    let root = common::fixture_root();
    let main_path = format!("{PROJECT}/{session_id}.jsonl");
    let main = fs::read(root.join(&main_path)).unwrap();
    let mut subs = Vec::new();
    walk(
        &root,
        &format!("{PROJECT}/{session_id}/subagents"),
        &mut subs,
    );
    subs.sort_by(|a, b| a.0.cmp(&b.0));
    let results_dir = format!("{PROJECT}/{session_id}/tool-results");
    let mut tool_results: Vec<(String, Vec<u8>)> = fs::read_dir(root.join(&results_dir))
        .into_iter()
        .flatten()
        .map(|e| {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            let rel = format!("{results_dir}/{name}");
            let bytes = fs::read(root.join(&rel)).unwrap();
            (rel, bytes)
        })
        .collect();
    tool_results.sort();
    Loaded {
        main_path,
        main,
        subs,
        tool_results,
    }
}

impl Loaded {
    fn derive(&self, session_id: &str) -> SessionOutput {
        self.derive_with(session_id, true)
    }

    fn derive_with(&self, session_id: &str, include_text: bool) -> SessionOutput {
        let subs: Vec<SubagentInput> = self
            .subs
            .iter()
            .map(|(rel, bytes, meta)| SubagentInput {
                transcript: TranscriptFile { path: rel, bytes },
                meta: meta
                    .as_ref()
                    .map(|(rel, bytes)| TranscriptFile { path: rel, bytes }),
            })
            .collect();
        let tool_results: Vec<TranscriptFile> = self
            .tool_results
            .iter()
            .map(|(rel, bytes)| TranscriptFile { path: rel, bytes })
            .collect();
        derive_session(&SessionInput {
            session_id,
            project: PROJECT,
            transcript: TranscriptFile {
                path: &self.main_path,
                bytes: &self.main,
            },
            subagents: &subs,
            tool_results: &tool_results,
            include_text,
        })
    }

    fn file(&self, path: &str) -> &[u8] {
        if path == self.main_path {
            return &self.main;
        }
        self.subs
            .iter()
            .find(|(rel, ..)| rel == path)
            .map(|(_, b, _)| b.as_slice())
            .or_else(|| {
                self.tool_results
                    .iter()
                    .find(|(rel, _)| rel == path)
                    .map(|(_, b)| b.as_slice())
            })
            .unwrap_or_else(|| panic!("no file {path}"))
    }
}

/// Every row's provenance names the exact line that defines it: the byte
/// range is one whole line of that file, its line number matches, and the
/// line carries the row's own id.
#[test]
fn provenance_points_at_the_defining_line() {
    for sid in SESSIONS {
        let loaded = load_session(sid);
        let out = loaded.derive(sid);
        let line_of = |p: &Provenance| -> String {
            let bytes = loaded.file(&p.source_path);
            let (start, end) = (p.byte_start as usize, p.byte_end as usize);
            assert!(
                start == 0 || bytes[start - 1] == b'\n',
                "{p:?} starts mid-line"
            );
            assert!(
                end == bytes.len() || bytes[end - 1] == b'\n',
                "{p:?} ends mid-line"
            );
            let newlines = bytes[..start].iter().filter(|&&b| b == b'\n').count();
            assert_eq!(newlines as i64 + 1, p.source_line, "{p:?}");
            String::from_utf8(bytes[start..end].to_vec()).unwrap()
        };
        for c in &out.cycles {
            assert!(line_of(&c.source).contains(&c.prompt_id), "{}", c.cycle_id);
        }
        for a in &out.api_calls {
            assert!(
                line_of(&a.source).contains(&a.request_id),
                "{}",
                a.request_id
            );
        }
        for t in &out.tool_calls {
            assert!(
                line_of(&t.source).contains(&t.tool_call_id),
                "{}",
                t.tool_call_id
            );
        }
        for t in &out.texts {
            if t.kind.ends_with("persisted_output") {
                // the whole file the CLI moved the output to
                let bytes = loaded.file(&t.source.source_path);
                assert_eq!(t.source.byte_end as usize, bytes.len());
                assert_eq!((t.source.byte_start, t.source.source_line), (0, 1));
                assert_eq!(t.text.as_bytes(), bytes);
                continue;
            }
            let line = line_of(&t.source);
            assert!(line.contains(&t.event_uuid), "{}", t.event_uuid);
            if let Some(id) = &t.tool_call_id {
                assert!(line.contains(id), "{id}");
            }
        }
        for t in &out.tool_inputs {
            let line = line_of(&t.source);
            assert!(line.contains(&t.tool_call_id), "{}", t.tool_call_id);
            // an object input is the JSON text the line holds
            let input = t.input.as_deref().unwrap();
            assert!(line.contains(input), "{input}");
        }
        for f in &out.file_touches {
            assert!(
                line_of(&f.source).contains("file-history"),
                "{:?}",
                f.source
            );
        }
        for r in &out.file_reads {
            // the entry holding the call that read
            let line = line_of(&r.source);
            assert!(line.contains(&r.tool_call_id), "{}", r.tool_call_id);
            assert!(line.contains("tool_use"), "{}", r.tool_call_id);
        }
        for d in &out.diagnostics {
            // meta diagnostics point at the meta file, not a transcript line
            if d.kind == "malformed_line" || d.kind == "unknown_type" {
                assert!(!line_of(&d.first).trim().is_empty(), "{:?}", d.first);
            }
        }
    }
}

#[test]
fn derived_rows_match_snapshots() {
    for sid in SESSIONS {
        let out = load_session(sid).derive(sid);
        let json = serde_json::to_string_pretty(&out).unwrap() + "\n";
        common::assert_snapshot(&format!("derive-{sid}.json"), &json);

        // every row becomes exactly one record-batch row
        let batches = session_batches(&out).unwrap();
        let counts = [
            (batches.sessions.num_rows(), out.session.iter().count()),
            (batches.cycles.num_rows(), out.cycles.len()),
            (batches.api_calls.num_rows(), out.api_calls.len()),
            (batches.tool_calls.num_rows(), out.tool_calls.len()),
            (batches.file_touches.num_rows(), out.file_touches.len()),
            (batches.file_reads.num_rows(), out.file_reads.len()),
            (batches.subagents.num_rows(), out.subagents.len()),
            (batches.diagnostics.num_rows(), out.diagnostics.len()),
            (batches.texts.num_rows(), out.texts.len()),
            (batches.tool_inputs.num_rows(), out.tool_inputs.len()),
        ];
        for (batch_rows, derived_rows) in counts {
            assert_eq!(batch_rows, derived_rows, "{sid}");
        }
    }
}

/// Texts and tool inputs are read beside the facts and never change them.
#[test]
fn content_leaves_the_facts_alone() {
    for sid in SESSIONS {
        let loaded = load_session(sid);
        let facts = |mut out: SessionOutput| {
            out.texts.clear();
            out.tool_inputs.clear();
            out.file_touches.iter_mut().for_each(|f| f.path = None);
            out.file_reads.iter_mut().for_each(|f| f.path = None);
            out.subagents.iter_mut().for_each(|s| s.description = None);
            serde_json::to_string_pretty(&out).unwrap()
        };
        let without = loaded.derive_with(sid, false);
        assert!(without.texts.is_empty() && without.tool_inputs.is_empty());
        assert_eq!(facts(without), facts(loaded.derive(sid)), "{sid}");
    }
}

/// Every file a call showed the agent, with the lines where the transcript
/// says them: a `Read` by the CLI's own record of its result (a subagent's
/// by the numbers its result text carries), a shell command by what it asks
/// for. Calls that failed, output sent to a file and lines picked by `grep`
/// are no reads.
#[test]
fn file_reads_name_the_file_and_the_lines() {
    let sid = SESSIONS[0];
    let loaded = load_session(sid);
    let out = loaded.derive(sid);
    assert_eq!(
        common::file_reads(&out),
        [
            "toolu_01 Read /home/dev/synthetic/src/fetch.ts text 1-3 of 3 (result) whole",
            "toolu_r1 Read /home/dev/synthetic/src/retry.ts text 40-51 of 51 (result)",
            // the same lines again: asked for, not returned
            "toolu_r2 Read /home/dev/synthetic/src/retry.ts unchanged 40-59 (input)",
            "toolu_r4 Read /home/dev/synthetic/docs/flow.png image ? whole",
            // run in src/, the second after a `cd ../docs`
            "toolu_r5 sed /home/dev/synthetic/src/retry.ts text 10-30 (input)",
            "toolu_r5 cat /home/dev/synthetic/docs/fetch.md text 1-5 (input)",
            "toolu_r6 nl /home/dev/synthetic/src/fetch.ts text 2-3 (input)",
            "toolu_r6 tail /home/dev/synthetic/src/retry.ts text ?",
            "toolu_s2 Read /home/dev/synthetic/src/a.ts text 3-4 (numbered) sidechain",
            "toolu_s2c cat /home/dev/synthetic/src/b.ts text 1-$ (input) whole sidechain",
        ]
    );
    // a read joins its call, and the same file hashes alike whoever read it
    for r in &out.file_reads {
        let call = out
            .tool_calls
            .iter()
            .find(|t| t.tool_call_id == r.tool_call_id);
        let call = call.unwrap_or_else(|| panic!("no call {}", r.tool_call_id));
        assert_eq!((call.ts, &call.cycle_id), (r.ts, &r.cycle_id));
        assert!(!call.is_error);
    }
    let hash = |call: &str, reader: &str| {
        let read = out.file_reads.iter();
        let read = read.filter(|r| r.tool_call_id == call && r.reader == reader);
        read.map(|r| r.path_sha256.clone()).next().unwrap()
    };
    assert_eq!(hash("toolu_r1", "Read"), hash("toolu_r5", "sed"));
    assert_eq!(hash("toolu_01", "Read"), hash("toolu_r6", "nl"));
    // without text a read keeps the hash and the extension, not the path
    let facts = loaded.derive_with(sid, false);
    assert_eq!(facts.file_reads.len(), out.file_reads.len());
    assert!(facts.file_reads.iter().all(|r| r.path.is_none()));
    assert_eq!(
        facts.file_reads[0].path_sha256,
        out.file_reads[0].path_sha256
    );
    assert_eq!(facts.file_reads[0].ext.as_deref(), Some("ts"));
}
