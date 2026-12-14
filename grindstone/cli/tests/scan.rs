//! The scan end to end: datasets of the synthetic fixtures pinned as
//! snapshots, incremental re-scans, the manifest's format findings and the
//! integrity check. Regenerate after an intended change with
//! `UPDATE_SNAPSHOTS=1 cargo test --release` and read the diff.

mod common;

use serde_json::{json, Value};

fn jsonl(entries: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        out.extend(serde_json::to_vec(e).unwrap());
        out.push(b'\n');
    }
    out
}

fn prompt(version: &str) -> Value {
    json!({"type": "user", "uuid": "u1", "timestamp": "2026-11-01T10:00:00.000Z",
           "sessionId": "s1", "version": version, "promptId": "p1",
           "message": {"role": "user", "content": "Add a test"}})
}

fn response(version: &str) -> Value {
    json!({"type": "assistant", "uuid": "a1", "timestamp": "2026-11-01T10:00:02.000Z",
           "sessionId": "s1", "version": version, "requestId": "req_1",
           "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m",
                       "content": [{"type": "text", "text": "Done."}], "stop_reason": "end_turn",
                       "usage": {"input_tokens": 3, "output_tokens": 5,
                                 "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}})
}

fn scan(out: &std::path::Path, force: bool) {
    use grindstone_cli::scan::{self, ScanOpts};
    scan::run(ScanOpts {
        agent: scan::Agent::ClaudeCode,
        root: common::fixture_root(),
        out: out.to_path_buf(),
        since: None,
        projects: Vec::new(),
        globs: Vec::new(),
        include_text: false,
        force,
    })
    .unwrap();
}

fn render(out: &std::path::Path) -> String {
    let mut s = String::new();
    for (rel, dump) in common::dump_dataset(out, true) {
        s.push_str(&format!("## {rel}\n{dump}\n\n"));
    }
    s.push_str("## manifest.json\n");
    s.push_str(&common::manifest_snapshot(out));
    s.push('\n');
    s
}

#[test]
fn scan_dataset_matches_snapshot() {
    let out = common::scratch_dir("scan-fixtures");
    scan(&out, true);
    let first = render(&out);
    common::assert_snapshot("scan.txt", &first);

    // a second run over unchanged, complete sources is a no-op
    scan(&out, false);
    assert_eq!(
        render(&out),
        first,
        "incremental re-scan changed the dataset"
    );

    grindstone_cli::check::run(&common::fixture_root(), &out).unwrap();
}

#[test]
fn codex_scan_matches_snapshot() {
    use grindstone_cli::scan::{self, Agent, ScanOpts};
    let out = common::scratch_dir("scan-codex");
    let run = |force| {
        scan::run(ScanOpts {
            agent: Agent::Codex,
            root: common::codex_root(),
            out: out.clone(),
            since: None,
            projects: Vec::new(),
            globs: Vec::new(),
            include_text: false,
            force,
        })
        .unwrap()
    };
    run(true);
    let mut text = String::new();
    for (rel, dump) in common::dump_dataset(&out, true) {
        text.push_str(&format!("## {rel}\n{dump}\n\n"));
    }
    text.push_str("## manifest.json\n");
    text.push_str(&common::manifest_snapshot(&out));
    text.push('\n');
    common::assert_snapshot("scan-codex.txt", &text);

    // unchanged rollouts are skipped on the next run
    run(false);
    assert_eq!(
        common::manifest_snapshot(&out),
        text.rsplit("## manifest.json\n").next().unwrap().trim_end()
    );

    // a dataset holds one tool's transcripts
    let mixed = scan::run(ScanOpts {
        agent: Agent::ClaudeCode,
        root: common::fixture_root(),
        out: out.clone(),
        since: None,
        projects: Vec::new(),
        globs: Vec::new(),
        include_text: false,
        force: false,
    });
    assert!(mixed.is_err());
    grindstone_cli::check::run(&common::codex_root(), &out).unwrap();
}

/// The scan's manifest sums the checks up and names what to look at.
#[test]
fn scan_reports_versions_outside_the_verified_range() {
    use grindstone::diagnostics::Severity;
    use grindstone_cli::manifest::Manifest;
    use grindstone_cli::scan::{self, ScanOpts};

    let root = common::scratch_dir("formats-root");
    let out = common::scratch_dir("formats-out");
    let project = root.join("-p");
    std::fs::create_dir_all(&project).unwrap();
    let write = |name: &str, entries: &[Value]| {
        std::fs::write(project.join(name), jsonl(entries)).unwrap();
    };
    write("s1.jsonl", &[prompt("2.1.300"), response("2.1.300")]);
    write("s2.jsonl", &[prompt("2.1.400"), response("2.1.400")]);
    let mut drifted = response("2.1.401");
    drifted["message"]["usage"]["quantum_tokens"] = json!(1);
    write("s3.jsonl", &[prompt("2.1.401"), drifted]);
    write("s4.jsonl", &[prompt("2.0.50"), response("2.0.50")]);
    scan::run(ScanOpts {
        agent: scan::Agent::ClaudeCode,
        root: root.clone(),
        out: out.clone(),
        since: None,
        projects: Vec::new(),
        globs: Vec::new(),
        include_text: false,
        force: true,
    })
    .unwrap();

    let m = Manifest::load(&out).unwrap().unwrap();
    let v = |ver: &str| {
        let s = &m.formats.cli_versions[ver];
        (s.fit.as_str(), s.sessions, s.sessions_with_drift)
    };
    assert_eq!(v("2.1.300"), ("verified", 1, 0));
    assert_eq!(v("2.1.400"), ("newer", 1, 0));
    assert_eq!(v("2.1.401"), ("newer", 1, 1));
    assert_eq!(v("2.0.50"), ("older", 1, 0));

    let lines = m.format_findings(10);
    let has = |sev: Severity, text: &str| lines.iter().any(|(s, l)| *s == sev && l.contains(text));
    assert!(
        has(
            Severity::Warning,
            "claude-code 2.0.50, older than claude-code/2.1"
        ),
        "{lines:#?}"
    );
    assert!(
        has(
            Severity::Info,
            "claude-code 2.1.400, newer than claude-code/2.1"
        ),
        "{lines:#?}"
    );
    assert!(has(Severity::Warning, "2.1.401, newer than claude-code/2.1 is verified for (2.1.245–2.1.322); 1 of them differ"), "{lines:#?}");
    assert!(has(Severity::Warning, "unknown_field assistant.message.usage.quantum_tokens: 1× in 1 session(s), first at -p/s3.jsonl:2"), "{lines:#?}");

    grindstone_cli::check::run(&root, &out).unwrap();
}

#[test]
fn antigravity_scan_with_sqlite_workspace_lookup() {
    use grindstone_cli::scan::{self, Agent, ScanOpts};

    // Copy fixtures into scratch and add a synthetic conversation_summaries.db
    // so the CLI resolves the root conversation's workspace URI read-only.
    let root = common::scratch_dir("antigravity-root");
    fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let to = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &to);
            } else {
                std::fs::copy(entry.path(), &to).unwrap();
            }
        }
    }
    copy_dir(&common::antigravity_root(), &root);

    let db = rusqlite::Connection::open(root.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            workspace_uris TEXT NOT NULL
        );
        INSERT INTO conversation_summaries VALUES (
            'a1b2c3d4-0000-4000-8000-000000000001',
            '[\"file:///home/dev/synthetic\"]'
        );",
    )
    .unwrap();
    drop(db);

    let out = common::scratch_dir("scan-antigravity");
    scan::run(ScanOpts {
        agent: Agent::Antigravity,
        root: root.clone(),
        out: out.clone(),
        since: None,
        projects: Vec::new(),
        globs: Vec::new(),
        include_text: true,
        force: true,
    })
    .unwrap();

    let first = render(&out);
    assert!(first.contains("antigravity/1.5"));
    assert!(first.contains("project=-home-dev-synthetic"));
    assert!(!first.contains("project=unknown"));

    // Incremental re-scan is a no-op
    scan::run(ScanOpts {
        agent: Agent::Antigravity,
        root: root.clone(),
        out: out.clone(),
        since: None,
        projects: Vec::new(),
        globs: Vec::new(),
        include_text: true,
        force: false,
    })
    .unwrap();
    assert_eq!(render(&out), first);

    grindstone_cli::check::run(&root, &out).unwrap();
}

#[test]
fn kai_scan_default_and_glob_deduplicates_shared_meta_and_rejects_bad_globs() {
    use grindstone_cli::manifest::Manifest;
    use grindstone_cli::scan::{self, Agent, ScanOpts};

    let root = common::scratch_dir("kai-root");
    let burst_dir = root.join("audit-demo/sessions/hunt-deadbeef");
    let arm1 = burst_dir.join("runs/1/arms/agent");
    let arm2 = burst_dir.join("runs/2/arms/agent");
    let baseline = root.join("audit-demo/baseline");
    std::fs::create_dir_all(&arm1).unwrap();
    std::fs::create_dir_all(&arm2).unwrap();
    std::fs::create_dir_all(&baseline).unwrap();
    std::fs::write(baseline.join("ignored.jsonl"), "{}\n").unwrap();

    std::fs::write(
        burst_dir.join("burst.json"),
        serde_json::to_vec(&json!({
            "format": "kai-burst-result/1",
            "id": "deadbeef",
            "state": "done",
            "started_ms": 1796245000000i64,
            "ended_ms": 1796246500000i64,
            "runs": [
                {"n": 1, "branch": "demo-sonnet", "submitted_ms": 1796245000000i64, "ended_ms": 1796245100000i64},
                {"n": 2, "branch": "demo-dsh", "submitted_ms": 1796245000000i64, "ended_ms": 1796246500000i64}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // Arm 1: completed claude-code run
    std::fs::write(
        arm1.join("agent.json"),
        serde_json::to_vec(&json!({
            "agent": "claude-code",
            "model": "claude-sonnet-5-5",
            "effort": "high",
            "session_id": "kai-sid-claude-1",
            "outcome": "closed",
            "vm": {"outcome": "exited", "exit_code": 0, "wall_ms": 100000}
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        arm1.join("events.jsonl"),
        jsonl(&[
            json!({"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"claude","claude":"2.1.323"}}),
            json!({"format":"kai-agent-session/1","seq":2,"kind":"event","turn":1,"session_id":"kai-sid-claude-1","payload":{"type":"system","subtype":"init","cwd":"/job/tree","model":"claude-sonnet-5-5","claude_code_version":"2.1.323"}}),
            json!({"format":"kai-agent-session/1","seq":3,"kind":"event","turn":1,"session_id":"kai-sid-claude-1","payload":{"type":"assistant","message":{"id":"msg_a","model":"claude-sonnet-5-5","stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":50,"cache_read_input_tokens":200,"cache_creation_input_tokens":0},"content":[{"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"ls"}}]}}}),
            json!({"format":"kai-agent-session/1","seq":4,"kind":"event","turn":1,"session_id":"kai-sid-claude-1","payload":{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":"ok","is_error":false}]}}}),
            json!({"format":"kai-agent-session/1","seq":5,"kind":"result","turn":1,"session_id":"kai-sid-claude-1","payload":{"type":"result","is_error":false,"result":"done"}}),
            json!({"format":"kai-agent-session/1","seq":6,"kind":"closed","payload":{}}),
        ]),
    )
    .unwrap();

    // Arm 2: timed-out dsh run
    std::fs::write(
        arm2.join("agent.json"),
        serde_json::to_vec(&json!({
            "agent": "dsh",
            "model": "deepseek/deepseek-v4.1-flash",
            "version": "0.2.2-rc.5",
            "session_id": "kai-sid-dsh-2",
            "outcome": "failed",
            "reason": "session protocol failed: unexpected EOF",
            "vm": {"outcome": "timeout", "wall_ms": 1500000}
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        arm2.join("events.jsonl"),
        jsonl(&[
            json!({"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"dsh","dsh":"0.2.2-rc.5"}}),
            json!({"format":"kai-agent-session/1","seq":2,"kind":"event","turn":1,"session_id":"kai-sid-dsh-2","payload":{"type":"session","cwd":"/job/tree"}}),
            json!({"format":"kai-agent-session/1","seq":3,"kind":"event","turn":1,"session_id":"kai-sid-dsh-2","payload":{"type":"status","phase":"turn_start","turn":1}}),
            json!({"format":"kai-agent-session/1","seq":4,"kind":"event","turn":1,"session_id":"kai-sid-dsh-2","payload":{"type":"status","phase":"step_start","step":1,"turn":1}}),
            json!({"format":"kai-agent-session/1","seq":5,"kind":"event","turn":1,"session_id":"kai-sid-dsh-2","payload":{"type":"tool_call","tool":"bash","callId":"c1","input":{"command":"git status"}}}),
            json!({"format":"kai-agent-session/1","seq":6,"kind":"event","turn":1,"session_id":"kai-sid-dsh-2","payload":{"type":"status","phase":"step_end","step":1,"turn":1,"usage":{"inputTokens":100,"cacheReadTokens":900,"outputTokens":40,"totalTokens":1040}}}),
            json!({"format":"kai-agent-session/1","seq":7,"kind":"event","turn":1,"session_id":"kai-sid-dsh-2","payload":{"type":"tool_result","callId":"c1","result":"fatal: dubious ownership\n[exit code: 128]"}}),
        ]),
    )
    .unwrap();

    // 1. Default layout discovery (no --glob)
    let out_default = common::scratch_dir("scan-kai-default");
    scan::run(ScanOpts {
        agent: Agent::Kai,
        root: root.clone(),
        out: out_default.clone(),
        since: None,
        projects: Vec::new(),
        globs: Vec::new(),
        include_text: false,
        force: true,
    })
    .unwrap();
    let m_default = Manifest::load(&out_default).unwrap().unwrap();
    assert_eq!(m_default.config.agent, "kai");
    assert_eq!(m_default.tables["sessions"].rows, 2);
    assert_eq!(m_default.tables["api_calls"].rows, 2);
    assert_eq!(m_default.tables["tool_calls"].rows, 2);
    // Shared burst.json must be deduplicated in manifest.sources!
    let burst_entries = m_default
        .sources
        .iter()
        .filter(|s| s.path.ends_with("burst.json"))
        .count();
    assert_eq!(burst_entries, 1, "shared burst.json must appear once");
    assert!(m_default
        .diagnostics
        .iter()
        .any(|d| d.kind == "kai_vm_timeout"));
    grindstone_cli::check::run(&root, &out_default).unwrap();

    // Incremental re-scan is a no-op
    let snap = render(&out_default);
    scan::run(ScanOpts {
        agent: Agent::Kai,
        root: root.clone(),
        out: out_default.clone(),
        since: None,
        projects: Vec::new(),
        globs: Vec::new(),
        include_text: false,
        force: false,
    })
    .unwrap();
    assert_eq!(render(&out_default), snap);

    // 2. Explicit --glob discovery produces identical counts, and narrowed --glob selects 1 arm
    let out_glob = common::scratch_dir("scan-kai-glob");
    scan::run(ScanOpts {
        agent: Agent::Kai,
        root: root.clone(),
        out: out_glob.clone(),
        since: None,
        projects: Vec::new(),
        globs: vec!["*/sessions/*/runs/2/arms/*/events.jsonl".into()],
        include_text: false,
        force: true,
    })
    .unwrap();
    let m_glob = Manifest::load(&out_glob).unwrap().unwrap();
    assert_eq!(m_glob.tables["sessions"].rows, 1);
    grindstone_cli::check::run(&root, &out_glob).unwrap();

    // 3. Fail-closed rejection of traversal and absolute --glob patterns
    for bad in ["../escape/*.jsonl", "/etc/passwd", "unclosed/[abc"] {
        let res = scan::run(ScanOpts {
            agent: Agent::Kai,
            root: root.clone(),
            out: out_glob.clone(),
            since: None,
            projects: Vec::new(),
            globs: vec![bad.into()],
            include_text: false,
            force: false,
        });
        assert!(res.is_err(), "expected bad glob {bad:?} to fail closed");
    }

    // 4. --glob also filters Claude Code sessions while keeping subagents intact
    let out_cc_glob = common::scratch_dir("scan-cc-glob");
    scan::run(ScanOpts {
        agent: Agent::ClaudeCode,
        root: common::fixture_root(),
        out: out_cc_glob.clone(),
        since: None,
        projects: Vec::new(),
        globs: vec!["*/*00000000000a.jsonl".into()],
        include_text: false,
        force: true,
    })
    .unwrap();
    let m_cc = Manifest::load(&out_cc_glob).unwrap().unwrap();
    assert_eq!(m_cc.tables["sessions"].rows, 1);
    assert!(m_cc.tables["subagents"].rows > 0);
    grindstone_cli::check::run(&common::fixture_root(), &out_cc_glob).unwrap();
}
