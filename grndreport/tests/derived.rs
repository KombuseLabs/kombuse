//! Sessions grindstone derives in memory from its synthetic fixtures
//! (`grindstone/tests/fixtures`), as a `Dataset` without Parquet or DuckDB:
//! the `sessions` table at every grain, and, with DuckDB, the same table
//! read back from the Parquet files grindstone's batches make.

use std::path::{Path, PathBuf};

use grindstone::layout::group;
use grindstone::{Agent, SessionOutput, TranscriptFile};
use grndreport::derived;
use grndreport::sessions::{self, Grain, Options, Table};

fn files(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    let mut paths = Vec::new();
    walk(root, &mut paths);
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, std::fs::read(&p).unwrap())
        })
        .collect()
}

/// Every session of grindstone's Claude Code and Codex fixtures.
fn outputs() -> Vec<SessionOutput> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../grindstone/tests/fixtures");
    let mut out = Vec::new();
    for (agent, dir) in [(Agent::ClaudeCode, "projects"), (Agent::Codex, "codex")] {
        let held = files(&base.join(dir));
        let transcripts: Vec<TranscriptFile> = held
            .iter()
            .map(|(path, bytes)| TranscriptFile { path, bytes })
            .collect();
        let g = group(agent, transcripts, |f| f.path);
        out.extend(g.sessions.iter().map(|s| s.derive(false)));
    }
    out
}

fn table(ds: &grndreport::model::Dataset, grain: Grain) -> Table {
    sessions::table(ds, &options(grain)).unwrap()
}

fn options(grain: Grain) -> Options {
    Options {
        dataset_dir: "fixtures".into(),
        grain,
        metrics: vec![],
        pricing: None,
        sort: None,
        top: None,
        filter_from: None,
        filter_to: None,
        filter_projects: vec![],
        labels: Default::default(),
    }
}

#[test]
fn in_memory_sessions_by_grain() {
    let ds = derived::dataset(&outputs());
    assert_eq!(ds.manifest.local_tz, "UTC");
    assert!(ds.columns["subagents"].contains("workflow"));

    let t = table(&ds, Grain::Unit);
    let kinds = |t: &Table| {
        let mut v: Vec<&str> = t.rows.iter().map(|r| r.kind).collect();
        v.sort();
        v
    };
    assert_eq!(
        kinds(&t),
        [
            "child-thread",
            "child-thread",
            "main",
            "main",
            "subagent",
            "subagent",
            "subagent",
            "subagent",
            "subagent",
            "thread",
            "thread",
            "workflow-agent"
        ]
    );
    // A subagent row: its own transcript, its session as parent, no cycles
    // and no declared cost of its own.
    let a1 = t.rows.iter().find(|r| r.unit == "agent-a1").unwrap();
    let main = a1.parent.as_deref().unwrap();
    assert_eq!(a1.metrics["prompts"].unwrap().value(), Some(0.0));
    let c = a1.metrics["cost_declared"].unwrap();
    assert_eq!((c.value(), c.n, c.of), (None, 0, 1));
    assert!(a1.metrics["requests"].unwrap().value().unwrap() > 0.0);

    // The session's units add up to its row at grain session for every sum
    // over requests, tool calls and cycles.
    let s = table(&ds, Grain::Session);
    let whole = s.rows.iter().find(|r| r.unit == main).unwrap();
    for id in [
        "requests",
        "input_total",
        "output",
        "tool_calls",
        "tool_errors",
        "prompts",
    ] {
        let parts: f64 = t
            .rows
            .iter()
            .filter(|r| r.unit == main || r.parent.as_deref() == Some(main))
            .map(|r| r.metrics[id].unwrap().value().unwrap())
            .sum();
        assert_eq!(Some(parts), whole.metrics[id].unwrap().value(), "{id}");
    }
    // Totals do not depend on the grain.
    assert_eq!(t.totals, s.totals);
    assert_eq!(table(&ds, Grain::Root).totals, s.totals);
    // Root folds the Codex child threads into their thread.
    assert_eq!(table(&ds, Grain::Root).rows.len(), s.rows.len() - 2);

    // Groups of transcripts by kind: their totals, each over its own items,
    // add up to the whole for every sum over requests and tool calls.
    let c = grndreport::cohorts::table(
        &ds,
        &grndreport::cohorts::Options {
            sessions: options(Grain::Unit),
            by: vec!["kind".parse().unwrap()],
        },
    )
    .unwrap();
    assert_eq!(c.groups.len(), 5);
    for id in ["requests", "output", "tool_calls", "tool_errors"] {
        let parts: f64 = c
            .groups
            .iter()
            .map(|g| g.metrics[id].total.unwrap().value().unwrap())
            .sum();
        assert_eq!(Some(parts), t.totals[id].unwrap().value(), "{id}");
    }
}

/// The same sessions written as grindstone writes them and read back with
/// DuckDB give the same table, value for value, at every grain.
#[cfg(feature = "duckdb")]
#[test]
fn parquet_and_memory_agree() {
    use parquet::arrow::ArrowWriter;
    use parquet::file::metadata::KeyValue;
    use parquet::file::properties::WriterProperties;

    let outs = outputs();
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("manifest.json"),
        format!(
            r#"{{"dataset": "grindstone", "schema_version": "{}", "local_tz": "UTC",
                "config": {{"idle_threshold_ms": 1800000}}}}"#,
            grindstone::tables::SCHEMA_VERSION
        ),
    )
    .unwrap();
    for (i, out) in outs.iter().enumerate() {
        let b = grindstone::session_batches(out).unwrap();
        for (table, batch) in b.facts() {
            if batch.num_rows() == 0 {
                continue;
            }
            let path = tmp.path().join(format!("facts/{table}/s{i}.parquet"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let props = WriterProperties::builder()
                .set_key_value_metadata(Some(vec![KeyValue::new(
                    "grindstone.schema_version".into(),
                    grindstone::tables::SCHEMA_VERSION.to_string(),
                )]))
                .build();
            let mut w = ArrowWriter::try_new(
                std::fs::File::create(&path).unwrap(),
                batch.schema(),
                Some(props),
            )
            .unwrap();
            w.write(batch).unwrap();
            w.close().unwrap();
        }
    }
    let read = grndreport::load(tmp.path(), &grndreport::Filter::default()).unwrap();
    assert!(read.warnings.is_empty(), "{:?}", read.warnings);
    let mem = derived::dataset(&outs);
    for grain in [Grain::Session, Grain::Root, Grain::Unit] {
        let (a, b) = (table(&read, grain), table(&mem, grain));
        assert_eq!(
            sessions::render_long(&a),
            sessions::render_long(&b),
            "{grain:?}"
        );
        assert_eq!(a.totals, b.totals);
    }
}

/// Reading the fixture roots from disk with grindstone's `fs` gives the same
/// table as grouping and deriving the bytes here.
#[cfg(feature = "fs")]
#[test]
fn roots_on_disk_match_derived_bytes() {
    use grndreport::derived::{from_roots, Root};
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../grindstone/tests/fixtures");
    let ds = from_roots(&[
        Root {
            path: base.join("projects"),
            agent: Agent::ClaudeCode,
        },
        Root {
            path: base.join("codex"),
            agent: Agent::Codex,
        },
    ])
    .unwrap();
    assert!(ds.warnings.is_empty(), "{:?}", ds.warnings);
    let mem = derived::dataset(&outputs());
    for grain in [Grain::Session, Grain::Root, Grain::Unit] {
        assert_eq!(
            sessions::render_long(&table(&ds, grain)),
            sessions::render_long(&table(&mem, grain)),
            "{grain:?}"
        );
    }
    assert!(table(&ds, Grain::Unit)
        .rows
        .iter()
        .any(|r| r.unit == "agent-a1"));
    // Only an unreadable root is an error.
    assert!(from_roots(&[Root {
        path: base.join("no-such-root"),
        agent: Agent::ClaudeCode,
    }])
    .is_err());

    // Antigravity conversations: root + subagent fold under Grain::Root and stay
    // distinct threads (never misclassified as a Claude subagent by filename stem).
    let ag = from_roots(&[Root {
        path: base.join("antigravity"),
        agent: Agent::Antigravity,
    }])
    .unwrap();
    assert!(ag.warnings.is_empty(), "{:?}", ag.warnings);
    assert_eq!(ag.sessions.len(), 2);
    let ag_sess = table(&ag, Grain::Session);
    assert_eq!(ag_sess.rows.len(), 2);
    assert!(ag_sess.rows.iter().any(|r| r.kind == "thread"));
    assert!(ag_sess.rows.iter().any(|r| r.kind == "child-thread"));
    let ag_root = table(&ag, Grain::Root);
    assert_eq!(ag_root.rows.len(), 1);
    assert_eq!(ag_root.rows[0].kind, "thread");
    let ag_unit = table(&ag, Grain::Unit);
    assert_eq!(ag_unit.rows.len(), 2);
    assert!(ag_unit.rows.iter().all(|r| r.unit != "transcript_full"));

    // Kai runs: one session per events.jsonl, never misclassified as a Claude
    // subagent named "events", and grouped cleanly by entrypoint (claude-code vs dsh).
    let kai_root = std::env::temp_dir().join(format!("grndreport-kai-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&kai_root);
    let burst = kai_root.join("audit-sample/sessions/hunt-1");
    let arm1 = burst.join("runs/1/arms/agent");
    let arm2 = burst.join("runs/2/arms/agent");
    std::fs::create_dir_all(&arm1).unwrap();
    std::fs::create_dir_all(&arm2).unwrap();
    std::fs::write(
        burst.join("burst.json"),
        r#"{"format":"kai-burst-result/1","id":"1","runs":[{"n":1,"submitted_ms":1796245000000,"ended_ms":1796245060000},{"n":2,"submitted_ms":1796245000000,"ended_ms":1796246500000}]}"#,
    )
    .unwrap();
    std::fs::write(
        arm1.join("agent.json"),
        r#"{"agent":"claude-code","model":"claude-sonnet-5-5","session_id":"kai-cl-1","outcome":"closed","vm":{"outcome":"exited","exit_code":0,"wall_ms":60000}}"#,
    )
    .unwrap();
    std::fs::write(
        arm1.join("events.jsonl"),
        concat!(
            r#"{"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"claude","claude":"2.1.323"}}"#, "\n",
            r#"{"format":"kai-agent-session/1","seq":2,"kind":"event","turn":1,"session_id":"kai-cl-1","payload":{"type":"assistant","message":{"id":"m1","model":"claude-sonnet-5-5","stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":100},"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}}"#, "\n",
            r#"{"format":"kai-agent-session/1","seq":3,"kind":"event","turn":1,"session_id":"kai-cl-1","payload":{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok","is_error":false}]}}}"#, "\n",
            r#"{"format":"kai-agent-session/1","seq":4,"kind":"closed","payload":{}}"#, "\n"
        ),
    )
    .unwrap();
    std::fs::write(
        arm2.join("agent.json"),
        r#"{"agent":"dsh","model":"deepseek/deepseek-v4.1-flash","session_id":"kai-dsh-2","outcome":"failed","reason":"unexpected EOF","vm":{"outcome":"timeout","wall_ms":1500000}}"#,
    )
    .unwrap();
    std::fs::write(
        arm2.join("events.jsonl"),
        concat!(
            r#"{"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"dsh","dsh":"0.2.2-rc.5"}}"#, "\n",
            r#"{"format":"kai-agent-session/1","seq":2,"kind":"event","turn":1,"session_id":"kai-dsh-2","payload":{"type":"status","phase":"step_start","step":1,"turn":1}}"#, "\n",
            r#"{"format":"kai-agent-session/1","seq":3,"kind":"event","turn":1,"session_id":"kai-dsh-2","payload":{"type":"tool_call","tool":"bash","callId":"c1","input":{"command":"pwd"}}}"#, "\n",
            r#"{"format":"kai-agent-session/1","seq":4,"kind":"event","turn":1,"session_id":"kai-dsh-2","payload":{"type":"status","phase":"step_end","step":1,"turn":1,"usage":{"inputTokens":50,"cacheReadTokens":500,"outputTokens":30,"totalTokens":580}}}"#, "\n",
            r#"{"format":"kai-agent-session/1","seq":5,"kind":"event","turn":1,"session_id":"kai-dsh-2","payload":{"type":"tool_result","callId":"c1","result":"/job/tree\n[exit code: 0]"}}"#, "\n"
        ),
    )
    .unwrap();

    let kai_ds = from_roots(&[Root {
        path: kai_root.clone(),
        agent: Agent::Kai,
    }])
    .unwrap();
    let _ = std::fs::remove_dir_all(&kai_root);
    assert!(kai_ds.warnings.is_empty(), "{:?}", kai_ds.warnings);
    assert_eq!(kai_ds.sessions.len(), 2);
    assert_eq!(kai_ds.tool_calls.len(), 2);
    assert_eq!(kai_ds.api_calls.len(), 2);
    assert!(kai_ds.tool_calls.iter().all(|t| t.unit.is_none()));
    let kai_unit = table(&kai_ds, Grain::Unit);
    assert_eq!(kai_unit.rows.len(), 2);
    assert!(kai_unit
        .rows
        .iter()
        .all(|r| r.unit != "events" && r.kind == "thread" && r.project_label == "audit-sample"));
}
