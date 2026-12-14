//! The `sessions` preset on the shared synthetic dataset plus three Codex
//! threads: per-session values against hand-computed ones, grains, coverage,
//! every renderer, and the long form read back by `compare`.
#![cfg(feature = "duckdb")]

mod common;

use std::path::Path;

use common::*;
use grndreport::compare::{self, Source};
use grndreport::sessions::{self, Grain, Options, Row, Table};
use grndreport::{load, Filter, Measure, Pricing};

const MIN: i64 = 60_000;

/// Codex threads in files of their own shape (with `agent`,
/// `parent_session_id` and `declared_cost_usd`, which the Claude Code files
/// lack): T1 spawned T2; T3's parent is not in the data.
fn codex(dir: &Path) {
    let f = dir.join("facts");
    let t1 = T0 + 30 * H; // 2025-08-13T18:00:00Z
    write(
        &f.join("sessions/project=gamma/date=2025-08-13/T1.parquet"),
        vec![
            ("session_id", strs(&["T1", "T2", "T3"])),
            ("project", strs(&["gamma", "gamma", "gamma"])),
            ("agent", dict(&["codex", "codex", "codex"])),
            ("parent_session_id", stro(&[None, Some("T1"), Some("gone")])),
            ("start_ts", ts(&[t1, t1 + 10 * MIN, T0 + 40 * H])),
            ("end_ts", ts(&[t1 + H, t1 + 40 * MIN, T0 + 41 * H])),
            ("wall_ms", i64s(&[H, 30 * MIN, H])),
            ("declared_cost_usd", f64o(&[Some(0.5), None, None])),
        ],
        Some("1.6.0"),
    );
    write(
        &f.join("cycles/project=gamma/date=2025-08-13/T1.parquet"),
        vec![
            ("cycle_id", strs(&["T1:1", "T2:1"])),
            ("session_id", strs(&["T1", "T2"])),
            ("prompt_ts", ts(&[t1, t1 + 10 * MIN])),
            ("prompt_kind", dict(&["chat", "agent"])),
            ("agent_active_ms", i64s(&[5 * MIN, 30 * MIN])),
            ("human_dwell_ms", i64o(&[None, None])),
            ("interrupted", bools(&[false, false])),
        ],
        Some("1.6.0"),
    );
    write(
        &f.join("api_calls/project=gamma/date=2025-08-13/T1.parquet"),
        vec![
            ("session_id", strs(&["T1", "T2", "T2"])),
            ("ts", ts(&[t1 + 1000, t1 + 11 * MIN, t1 + 20 * MIN])),
            ("model", dict(&["gpt-x", "gpt-x", "gpt-x"])),
            ("input_tokens", i64s(&[100, 10, 10])),
            ("output_tokens", i64s(&[50, 5, 5])),
            ("cache_read_tokens", i64s(&[900, 0, 0])),
            ("cache_write_tokens", i64s(&[0, 0, 0])),
            ("thinking_tokens", i64s(&[20, 0, 0])),
        ],
        Some("1.6.0"),
    );
    write(
        &f.join("tool_calls/project=gamma/date=2025-08-13/T2.parquet"),
        vec![
            ("session_id", strs(&["T2"])),
            ("ts", ts(&[t1 + 12 * MIN])),
            ("tool_name", strs(&["exec"])),
            ("duration_ms", i64o(&[Some(1000)])),
            ("is_error", bools(&[true])),
            ("is_denied", bools(&[false])),
            ("retry_of", stro(&[None])),
        ],
        Some("1.6.0"),
    );
}

fn opts(grain: Grain) -> Options {
    Options {
        dataset_dir: "synthetic".into(),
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

fn build(dir: &Path, o: &Options) -> Table {
    let ds = load(dir, &Filter::default()).unwrap();
    sessions::table(&ds, o).unwrap()
}

fn row<'a>(t: &'a Table, unit: &str) -> &'a Row {
    t.rows.iter().find(|r| r.unit == unit).unwrap()
}

fn get(r: &Row, id: &str) -> Measure {
    r.metrics[id].unwrap_or_else(|| panic!("{id} is n/a"))
}

fn val(r: &Row, id: &str) -> Option<f64> {
    get(r, id).value()
}

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    dataset(tmp.path(), Some("1.0.0"));
    codex(tmp.path());
    tmp
}

#[test]
fn per_session_values() {
    let tmp = fixture();
    let t = build(tmp.path(), &opts(Grain::Session));
    let units: Vec<&str> = t.rows.iter().map(|r| r.unit.as_str()).collect();
    assert_eq!(units, ["A", "B", "C", "T1", "T2", "T3"]);
    assert!(!t.metrics.iter().any(|d| d.id == "cost_priced"));

    let a = row(&t, "A");
    assert_eq!(
        (a.provider.as_str(), a.kind, &a.parent),
        ("claude-code", "main", &None)
    );
    assert_eq!(a.project_label, "~/src/alpha");
    assert_eq!(val(a, "requests"), Some(3.0));
    assert_eq!(val(a, "input_total"), Some(10_400.0));
    assert_eq!(val(a, "input_uncached"), Some(100.0));
    assert_eq!(val(a, "cache_read"), Some(10_000.0));
    assert_eq!(val(a, "cache_write"), Some(300.0));
    assert_eq!(val(a, "output"), Some(1000.0));
    assert_eq!(val(a, "reasoning"), Some(400.0));
    let e = get(a, "tool_errors");
    assert_eq!((e.value(), e.n, e.of), (Some(1.0), 4, 4));
    assert_eq!(val(a, "tool_calls"), Some(4.0));
    assert_eq!(val(a, "tool_denials"), Some(1.0));
    assert_eq!(val(a, "tool_retries"), Some(1.0));
    assert_eq!(val(a, "prompts"), Some(2.0));
    assert_eq!(val(a, "user_prompts"), Some(2.0)); // chat and slash_command
    assert_eq!(val(a, "user_days"), Some(1.0));
    assert_eq!(val(a, "interrupted_cycles"), Some(1.0));
    assert_eq!(val(a, "wall_ms"), Some(H as f64));
    assert_eq!(val(a, "active_ms"), Some((30 * MIN) as f64));
    assert_eq!(val(a, "human_dwell_ms"), Some(MIN as f64));
    let f = get(a, "files_touched");
    assert_eq!((f.value(), f.n, f.of), (Some(2.0), 3, 3));
    // Event gaps: the two over 300 s (19:55 and 37:59) are left out, or
    // counted as 300 s each.
    assert_eq!(val(a, "active_ms_gap300_drop"), Some(125_900.0));
    assert_eq!(val(a, "active_ms_gap300_cap"), Some(725_900.0));
    // No declared cost in a file that has the column: no data, not 0.
    let c = get(a, "cost_declared");
    assert_eq!((c.value(), c.n, c.of), (None, 0, 1));

    // A session without tool calls: zero over zero items, not "no data".
    let c = row(&t, "C");
    let m = get(c, "tool_errors");
    assert_eq!((m.value(), m.n, m.of), (Some(0.0), 0, 0));

    let t2 = row(&t, "T2");
    assert_eq!((t2.provider.as_str(), t2.kind), ("codex", "child-thread"));
    assert_eq!(t2.parent.as_deref(), Some("T1"));
    assert_eq!(val(t2, "user_prompts"), Some(0.0)); // an agent turn
    assert_eq!(val(t2, "tool_errors"), Some(1.0));
    assert_eq!(row(&t, "T3").kind, "child-thread");
    assert_eq!(val(row(&t, "T1"), "cost_declared"), Some(0.5));

    // Totals are computed over every session, not added up from rows:
    // user prompts fall on 2025-08-12 (A, B) and 2025-08-13 (C, T1).
    assert_eq!(t.totals["requests"].unwrap().value(), Some(8.0));
    assert_eq!(t.totals["user_days"].unwrap().value(), Some(2.0));
    let d = t.totals["cost_declared"].unwrap();
    assert_eq!((d.value(), d.n, d.of), (Some(0.5), 1, 6));
}

#[test]
fn root_grain_folds_child_threads() {
    let tmp = fixture();
    let t = build(tmp.path(), &opts(Grain::Root));
    let units: Vec<&str> = t.rows.iter().map(|r| r.unit.as_str()).collect();
    assert_eq!(units, ["A", "B", "C", "T1", "T3"]);
    let r = row(&t, "T1");
    assert_eq!((r.kind, &r.parent), ("thread", &None));
    assert_eq!(r.sessions, ["T1", "T2"]);
    assert_eq!(val(r, "requests"), Some(3.0));
    assert_eq!(val(r, "input_total"), Some(1020.0));
    assert_eq!(val(r, "output"), Some(60.0));
    assert_eq!(val(r, "prompts"), Some(2.0));
    assert_eq!(val(r, "user_prompts"), Some(1.0));
    assert_eq!(val(r, "wall_ms"), Some((90 * MIN) as f64));
    let c = get(r, "cost_declared");
    assert_eq!((c.value(), c.n, c.of), (Some(0.5), 1, 2));
    // The parent is not in the data: T3 is its own root.
    let r = row(&t, "T3");
    assert_eq!((r.kind, &r.parent), ("thread", &None));
}

#[test]
fn selection_sorting_pricing_and_missing_columns() {
    let tmp = fixture();
    let mut o = opts(Grain::Session);
    o.metrics = vec!["output".into(), "cost_priced".into()];
    o.sort = Some("output".into());
    o.top = Some(2);
    let toml = tmp.path().join("pricing.toml");
    std::fs::write(
        &toml,
        "version = \"test\"\n[models.\"claude-opus\"]\ninput = 1.0\noutput = 2.0\n",
    )
    .unwrap();
    o.pricing = Some(Pricing::load(&toml).unwrap());
    let t = build(tmp.path(), &o);
    let ids: Vec<&str> = t.metrics.iter().map(|d| d.id).collect();
    assert_eq!(ids, ["output", "cost_priced"]);
    let units: Vec<&str> = t.rows.iter().map(|r| r.unit.as_str()).collect();
    assert_eq!(units, ["A", "B"]);
    assert_eq!(t.rows_total, 6);
    // A: 100 in, 1000 out at opus prices; B's sonnet call has no price.
    let c = get(&t.rows[0], "cost_priced");
    assert_eq!(c.n, 3);
    assert!((c.value().unwrap() - 2100.0e-6).abs() < 1e-12);
    let c = get(&t.rows[1], "cost_priced");
    assert_eq!((c.value(), c.n, c.of), (None, 0, 1));
    assert!(t.notes.iter().any(|n| n.contains("claude-sonnet-5")));

    o.metrics = vec!["nope".into()];
    let ds = load(tmp.path(), &Filter::default()).unwrap();
    assert!(sessions::table(&ds, &o)
        .unwrap_err()
        .contains("unknown metric"));

    // Tool call files without is_error: tool_errors is n/a, tool_calls is not.
    write(
        &tmp.path()
            .join("facts/tool_calls/project=alpha/date=2025-08-12/A.parquet"),
        vec![("session_id", strs(&["A"])), ("ts", ts(&[T0 + 2000]))],
        Some("1.0.0"),
    );
    std::fs::remove_file(
        tmp.path()
            .join("facts/tool_calls/project=gamma/date=2025-08-13/T2.parquet"),
    )
    .unwrap();
    let t = build(tmp.path(), &opts(Grain::Session));
    let a = row(&t, "A");
    assert_eq!(a.metrics["tool_errors"], None);
    assert_eq!(val(a, "tool_calls"), Some(1.0));
    assert!(t.notes.iter().any(|n| n.starts_with("tool_errors:")));
}

#[test]
fn renders_and_compares_its_long_form() {
    let tmp = fixture();
    let t = build(tmp.path(), &opts(Grain::Root));

    let json: serde_json::Value = serde_json::from_str(&sessions::render_json(&t)).unwrap();
    assert_eq!(json["metrics_version"], "1.3");
    assert_eq!(json["grain"], "root");
    assert_eq!(json["rows"][0]["metrics"]["requests"]["value"], 3.0);
    assert!(json["rows"][0]["metrics"]["cost_declared"]["value"].is_null());
    assert_eq!(json["metrics"][0]["id"], "requests");

    let md = sessions::render_markdown(&t);
    assert!(md.contains("## Metrics"));
    assert!(md.contains("| `active_ms_gap300_drop` | ms | session | derived |"));
    assert!(md.contains("no data"));
    assert!(md.contains("0.50 USD (1 of 2)"));

    let long = sessions::render_long(&t);
    let mut lines = long.lines();
    assert_eq!(
        lines.next(),
        Some("provider,unit,kind,parent,tag,metric,value,n,of,mark")
    );
    assert!(long.contains("\nclaude-code,A,main,,,requests,3,3,3,measured\n"));
    assert!(long.contains("\nclaude-code,A,main,,,cost_declared,,0,1,declared\n"));
    assert!(long.contains("\ncodex,T1,thread,,,input_total,1020,3,3,measured\n"));

    // compare reads the long form as a side; one value changed on the right.
    let left = tmp.path().join("left.csv");
    let right = tmp.path().join("right.csv");
    std::fs::write(&left, &long).unwrap();
    std::fs::write(
        &right,
        long.replace(
            "codex,T1,thread,,,requests,3,3,3",
            "codex,T1,thread,,,requests,4,4,4",
        ),
    )
    .unwrap();
    let r = compare::compare(&compare::Options {
        left: Source::Long(left),
        right: Source::Long(right),
        left_label: "a".into(),
        right_label: "b".into(),
        vars: Default::default(),
        rollup: false,
        top: 5,
    })
    .unwrap();
    let codex = r.providers.iter().find(|p| p.provider == "codex").unwrap();
    assert_eq!(codex.units_both, 2);
    let req = codex
        .metrics
        .iter()
        .find(|m| m.metric == "requests")
        .unwrap();
    assert_eq!((req.compared, req.equal, req.right_higher), (2, 1, 1));
    let claude = r
        .providers
        .iter()
        .find(|p| p.provider == "claude-code")
        .unwrap();
    let cost = claude
        .metrics
        .iter()
        .find(|m| m.metric == "cost_declared")
        .unwrap();
    assert_eq!(cost.compared, 0); // null on both sides
}

#[test]
fn labels_and_cohorts() {
    use grndreport::cohorts::{self, Dim};
    use grndreport::labels::Labels;

    let tmp = fixture();
    let ds = load(tmp.path(), &Filter::default()).unwrap();
    let mut labels = Labels::default();
    labels
        .add_csv("session,arm\nA,x\nB,x\nC,y\nT1,y\n")
        .unwrap();
    let mut o = opts(Grain::Root);
    o.labels = labels;

    // The long form carries a row's labels as its tag.
    let long = sessions::render_long(&sessions::table(&ds, &o).unwrap());
    assert!(long.contains("\nclaude-code,A,main,,arm=x,requests,3,3,3,measured\n"));
    assert!(long.contains("\ncodex,T3,thread,,,requests,"));

    let by = |v: &[&str]| -> Vec<Dim> { v.iter().map(|d| d.parse().unwrap()).collect() };
    let c = cohorts::table(
        &ds,
        &cohorts::Options {
            sessions: o.clone(),
            by: by(&["label:arm"]),
        },
    )
    .unwrap();
    let keys: Vec<Option<&str>> = c
        .groups
        .iter()
        .map(|g| g.key["label:arm"].as_deref())
        .collect();
    assert_eq!(keys, [Some("x"), Some("y"), None]); // by rows, then key
    let g = |v: Option<&str>| {
        c.groups
            .iter()
            .find(|g| g.key["label:arm"].as_deref() == v)
            .unwrap()
    };

    // x: rows A (3 requests) and B (1).
    let x = g(Some("x"));
    assert_eq!(x.rows, 2);
    let req = &x.metrics["requests"];
    assert_eq!(req.total.unwrap().value(), Some(4.0));
    let d = req.per_row;
    assert_eq!(
        (d.n, d.of, d.p50, d.p90, d.mean),
        (2, 2, Some(1.0), Some(3.0), Some(2.0))
    );
    // A group's total is over its items: A and B prompt on one UTC day.
    assert_eq!(x.metrics["user_days"].total.unwrap().value(), Some(1.0));
    assert_eq!(x.metrics["user_days"].per_row.mean, Some(1.0));

    // y: C and the thread T1 with its child T2.
    let y = g(Some("y"));
    assert_eq!(y.rows, 2);
    assert_eq!(y.metrics["requests"].total.unwrap().value(), Some(4.0));
    let cd = &y.metrics["cost_declared"];
    let t = cd.total.unwrap();
    assert_eq!((t.value(), t.n, t.of), (Some(0.5), 1, 3));
    assert_eq!(
        (cd.per_row.n, cd.per_row.of, cd.per_row.p50),
        (1, 2, Some(0.5))
    );

    // T3 has no label: a group of its own, and a note says so.
    assert_eq!(g(None).rows, 1);
    assert!(c.notes.iter().any(|n| n.contains("no label:arm")));

    // No dimension: one group of every row; its totals are the table's.
    let all = cohorts::table(
        &ds,
        &cohorts::Options {
            sessions: o.clone(),
            by: vec![],
        },
    )
    .unwrap();
    assert_eq!((all.groups.len(), all.groups[0].rows), (1, 5));
    for (id, total) in &all.totals {
        assert_eq!(all.groups[0].metrics[id].total, *total, "{id}");
    }

    let md = cohorts::render_markdown(&c);
    assert!(md.contains("| label:arm | rows | requests |"));
    assert!(md.contains("| x | 2 | 4 |"));
    assert!(md.contains("### `requests`"));
    assert!(md.contains("| (none) |"));
    let json: serde_json::Value = serde_json::from_str(&cohorts::render_json(&c)).unwrap();
    assert_eq!(json["cohorts_version"], "1");
    assert_eq!(
        json["groups"][0]["metrics"]["requests"]["per_row"]["p90"],
        3.0
    );
    assert!("label:".parse::<Dim>().is_err());
}

/// Session R (project delta) with tool calls that carry grindstone 1.7's
/// hashes and exit codes.
fn tool_hashes(dir: &Path) {
    let f = dir.join("facts");
    let t = T0 + 50 * H;
    write(
        &f.join("sessions/project=delta/date=2025-08-14/R.parquet"),
        vec![
            ("session_id", strs(&["R"])),
            ("project", strs(&["delta"])),
            ("start_ts", ts(&[t])),
            ("end_ts", ts(&[t + H])),
            ("wall_ms", i64s(&[H])),
        ],
        Some("1.7.0"),
    );
    let main = "-delta/R.jsonl";
    let sub = "-delta/R/subagents/agent-x.jsonl";
    write(
        &f.join("tool_calls/project=delta/date=2025-08-14/R.parquet"),
        vec![
            ("session_id", strs(&["R"; 6])),
            (
                "ts",
                ts(&[t + 1000, t + 2000, t + 3000, t + 4000, t + 5000, t + 6000]),
            ),
            (
                "tool_name",
                strs(&["Bash", "Bash", "Bash", "Bash", "Read", "Bash"]),
            ),
            (
                "tool_category",
                strs(&["exec", "exec", "exec", "exec", "read", "exec"]),
            ),
            (
                "duration_ms",
                i64o(&[Some(100), Some(300), Some(200), None, Some(10), Some(50)]),
            ),
            ("result_bytes", i64s(&[10, 10, 20, 10, 5000, 7])),
            (
                "is_error",
                bools(&[false, false, true, false, false, false]),
            ),
            ("retry_of", stro(&[None; 6])),
            ("source_path", strs(&[main, main, main, sub, main, main])),
            (
                "exit_code",
                i64o(&[None, None, Some(1), None, None, Some(0)]),
            ),
            (
                "input_sha256",
                stro(&[
                    Some("i1"),
                    Some("i1"),
                    Some("i1"),
                    Some("i1"),
                    Some("i2"),
                    Some("i3"),
                ]),
            ),
            (
                "result_sha256",
                stro(&[
                    Some("r1"),
                    Some("r1"),
                    Some("r2"),
                    Some("r1"),
                    None,
                    Some("r3"),
                ]),
            ),
            (
                "result_source",
                stro(&[
                    Some("transcript"),
                    Some("transcript"),
                    Some("transcript"),
                    Some("transcript"),
                    Some("missing"),
                    Some("transcript"),
                ]),
            ),
        ],
        Some("1.7.0"),
    );
}

#[test]
fn repeated_calls_exits_and_the_tools_table() {
    let tmp = fixture();
    tool_hashes(tmp.path());
    let only_delta = Filter {
        projects: vec!["delta".into()],
        ..Default::default()
    };
    let ds = load(tmp.path(), &only_delta).unwrap();
    let t = sessions::table(&ds, &opts(Grain::Session)).unwrap();
    let r = row(&t, "R");
    // The second call repeats the first; the third has another result; the
    // fourth is the same call in a subagent's transcript; the Read's moved
    // output has no result hash.
    let m = get(r, "repeated_tool_calls");
    assert_eq!((m.value(), m.n, m.of), (Some(1.0), 5, 6));
    let m = get(r, "tool_nonzero_exits");
    assert_eq!((m.value(), m.n, m.of), (Some(1.0), 6, 6));
    assert_eq!(val(r, "tool_result_bytes"), Some(5057.0));

    // At grain unit the subagent's call is its own transcript's.
    let u = sessions::table(&ds, &opts(Grain::Unit)).unwrap();
    assert_eq!(val(row(&u, "agent-x"), "repeated_tool_calls"), Some(0.0));
    assert_eq!(val(row(&u, "R"), "repeated_tool_calls"), Some(1.0));

    // A dataset without the 1.7 columns cannot know them.
    let old = load(tmp.path(), &Filter::default()).unwrap();
    let a = sessions::table(&old, &opts(Grain::Session)).unwrap();
    let m = get(row(&a, "A"), "repeated_tool_calls");
    assert_eq!((m.value(), m.n, m.of), (None, 0, 4));

    let tools = grndreport::tools::table(&ds, &opts(Grain::Session)).unwrap();
    let names: Vec<&str> = tools.rows.iter().map(|r| r.tool.as_str()).collect();
    assert_eq!(names, ["Bash", "Read"]);
    let bash = &tools.rows[0];
    assert_eq!(bash.metrics["tool_calls"].unwrap().value(), Some(5.0));
    assert_eq!(bash.metrics["tool_errors"].unwrap().value(), Some(1.0));
    assert_eq!(
        bash.metrics["repeated_tool_calls"].unwrap().value(),
        Some(1.0)
    );
    let d = bash.duration_ms;
    assert_eq!((d.n, d.of, d.p50, d.max), (4, 5, Some(100.0), Some(300.0)));
    assert_eq!(bash.duration_ms_total.value(), Some(650.0));
    let read = &tools.rows[1];
    let m = read.metrics["repeated_tool_calls"].unwrap();
    assert_eq!((m.value(), m.n, m.of), (None, 0, 1));
    assert_eq!(read.result_bytes.max, Some(5000.0));
    let md = grndreport::tools::render_markdown(&tools);
    assert!(md.contains("| Bash | exec | 5 |"));
    assert!(md.contains("| Read | 1 of 1 |"));
    let json: serde_json::Value =
        serde_json::from_str(&grndreport::tools::render_json(&tools)).unwrap();
    assert_eq!(json["tools_version"], "1");
}

#[test]
fn tools_split_bash_classifies_subcommands_and_handles_missing_tool_inputs() {
    use grindstone::adapters::{derive_kai_session, KaiInput};
    use grindstone::session::TranscriptFile;

    // 1. Missing tool_inputs on Parquet fixture: soft fallback + honest note.
    let tmp = fixture();
    tool_hashes(tmp.path());
    let only_delta = Filter {
        projects: vec!["delta".into()],
        ..Default::default()
    };
    let mut ds = load(tmp.path(), &only_delta).unwrap();
    let loaded =
        grndreport::read::load_tool_commands(&[tmp.path().to_path_buf()], &mut ds).unwrap();
    assert!(!loaded);
    let unsplit = grndreport::tools::table_with_split(&ds, &opts(Grain::Session), true).unwrap();
    assert_eq!(unsplit.rows[0].tool, "Bash");
    assert!(unsplit.notes.iter().any(|n| n.contains("--split-bash")));

    // 2. Derived Kai session with include_text=true (populates ToolCall.command) + Parquet roundtrip.
    let events = [
        r#"{"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"dsh"}}"#,
        r#"{"format":"kai-agent-session/1","seq":2,"kind":"event","turn":1,"session_id":"sid-split-1","payload":{"type":"session","cwd":"/job/tree"}}"#,
        r#"{"format":"kai-agent-session/1","seq":3,"kind":"event","turn":1,"session_id":"sid-split-1","payload":{"type":"tool_call","tool":"bash","callId":"b1","input":{"command":"cd /tmp/cpg && joern --script q.sc --param cpgFile=t.cpg.bin"}}}"#,
        r#"{"format":"kai-agent-session/1","seq":4,"kind":"event","turn":1,"session_id":"sid-split-1","payload":{"type":"tool_result","callId":"b1","result":"ScriptRunner error\n[exit code: 1]"}}"#,
        r#"{"format":"kai-agent-session/1","seq":5,"kind":"event","turn":1,"session_id":"sid-split-1","payload":{"type":"tool_call","tool":"bash","callId":"b2","input":{"command":"cvc5 --tlimit=5000 witness.smt2"}}}"#,
        r#"{"format":"kai-agent-session/1","seq":6,"kind":"event","turn":1,"session_id":"sid-split-1","payload":{"type":"tool_result","callId":"b2","result":"sat"}}"#,
        r#"{"format":"kai-agent-session/1","seq":7,"kind":"event","turn":1,"session_id":"sid-split-1","payload":{"type":"tool_call","tool":"bash","callId":"b3","input":{"command":"ls /opt/joern/bin"}}}"#,
        r#"{"format":"kai-agent-session/1","seq":8,"kind":"event","turn":1,"session_id":"sid-split-1","payload":{"type":"tool_result","callId":"b3","result":"joern\ngosrc2cpg"}}"#,
        r#"{"format":"kai-agent-session/1","seq":9,"kind":"event","turn":1,"session_id":"sid-split-1","payload":{"type":"tool_call","tool":"bash","callId":"b4","input":{"command":"head -30 /opt/kai/agents/session/kai-emit-finding"}}}"#,
        r##"{"format":"kai-agent-session/1","seq":10,"kind":"event","turn":1,"session_id":"sid-split-1","payload":{"type":"tool_result","callId":"b4","result":"#!/usr/bin/env node"}}"##,
        r#"{"format":"kai-agent-session/1","seq":11,"kind":"closed","payload":{}}"#,
    ]
    .join("\n");
    let burst_json = r#"{"format":"kai-burst-result/1","id":"abc","state":"done","started_ms":1796245000000,"ended_ms":1796245010000,"runs":[{"n":1,"submitted_ms":1796245000000,"ended_ms":1796245010000}]}"#;
    let out = derive_kai_session(&KaiInput {
        session_id_hint: "hint",
        project_hint: "split-demo",
        run_id_hint: Some("1"),
        transcript: TranscriptFile {
            path: "split-demo/sessions/hunt-1/runs/1/arms/agent/events.jsonl",
            bytes: events.as_bytes(),
        },
        agent_meta: None,
        vm_result: None,
        burst_meta: Some(TranscriptFile {
            path: "split-demo/sessions/hunt-1/burst.json",
            bytes: burst_json.as_bytes(),
        }),
        manifest_meta: None,
        include_text: true,
    });

    let mem_ds = grndreport::derived::dataset(&[out]);
    let split = grndreport::tools::table_with_split(&mem_ds, &opts(Grain::Session), true).unwrap();
    let by_name: std::collections::BTreeMap<&str, &grndreport::tools::ToolRow> =
        split.rows.iter().map(|r| (r.tool.as_str(), r)).collect();
    assert!(by_name.contains_key("bash:joern_query"));
    assert!(by_name.contains_key("bash:cvc5"));
    assert!(by_name.contains_key("bash:other"));
    assert!(by_name.contains_key("bash:emit_helper_read"));
    assert_eq!(
        by_name["bash:joern_query"].metrics["tool_nonzero_exits"]
            .unwrap()
            .value(),
        Some(1.0)
    );
    assert_eq!(
        by_name["bash:cvc5"].metrics["tool_calls"].unwrap().value(),
        Some(1.0)
    );
    assert!(split.notes.is_empty());

    // 3. DuckDB Parquet roundtrip via `tool_inputs` + `load_tool_commands`.
    let pq_dir = tempfile::TempDir::new().unwrap();
    std::fs::write(
        pq_dir.path().join("manifest.json"),
        r#"{"schema_version":"1.9.0","generator":{"name":"grindstone","version":"0.7.0"}}"#,
    )
    .unwrap();
    let f = pq_dir.path().join("facts");
    let ts0 = T0 + 10 * H;
    write(
        &f.join("sessions/project=p/date=2025-08-12/S1.parquet"),
        vec![
            ("session_id", strs(&["S1"])),
            ("project", strs(&["p"])),
            ("start_ts", ts(&[ts0])),
            ("end_ts", ts(&[ts0 + 5000])),
            ("wall_ms", i64s(&[5000])),
        ],
        Some("1.9.0"),
    );
    write(
        &f.join("tool_calls/project=p/date=2025-08-12/S1.parquet"),
        vec![
            ("tool_call_id", strs(&["tc1", "tc2", "tc3"])),
            ("session_id", strs(&["S1", "S1", "S1"])),
            ("ts", ts(&[ts0 + 100, ts0 + 200, ts0 + 300])),
            ("tool_name", strs(&["bash", "bash", "read"])),
            ("tool_category", dict(&["exec", "exec", "read"])),
            ("is_sidechain", bools(&[false, false, false])),
            ("duration_ms", i64o(&[Some(120), Some(80), Some(10)])),
            ("input_bytes", i64s(&[40, 20, 15])),
            ("result_bytes", i64s(&[500, 100, 200])),
            ("is_error", bools(&[true, false, false])),
            ("is_denied", bools(&[false, false, false])),
            ("is_interrupted", bools(&[false, false, false])),
            ("exit_code", i64o(&[Some(1), Some(0), None])),
        ],
        Some("1.9.0"),
    );
    write(
        &pq_dir
            .path()
            .join("tool_inputs/project=p/date=2025-08-12/S1.parquet"),
        vec![
            ("tool_call_id", strs(&["tc1", "tc2", "tc_nested"])),
            ("session_id", strs(&["S1", "S1", "S1"])),
            ("nested", bools(&[false, false, true])),
            (
                "command",
                stro(&[
                    Some("cd /tmp/cpg && timeout 300 joern --script /tmp/cpg/q.sc"),
                    Some("CARGO_TARGET_DIR=/tmp/t1 cargo test --offline"),
                    Some("cvc5 ignored_nested.smt2"),
                ]),
            ),
        ],
        Some("1.9.0"),
    );

    let mut pq_ds = load(pq_dir.path(), &Filter::default()).unwrap();
    let ok =
        grndreport::read::load_tool_commands(&[pq_dir.path().to_path_buf()], &mut pq_ds).unwrap();
    assert!(ok);
    let pq_split =
        grndreport::tools::table_with_split(&pq_ds, &opts(Grain::Session), true).unwrap();
    let pq_map: std::collections::BTreeMap<&str, &grndreport::tools::ToolRow> =
        pq_split.rows.iter().map(|r| (r.tool.as_str(), r)).collect();
    assert_eq!(
        pq_map["bash:joern_query"].metrics["tool_errors"]
            .unwrap()
            .value(),
        Some(1.0)
    );
    assert_eq!(
        pq_map["bash:cargo_test"].metrics["tool_calls"]
            .unwrap()
            .value(),
        Some(1.0)
    );
    assert_eq!(
        pq_map["read"].metrics["tool_calls"].unwrap().value(),
        Some(1.0)
    );
    assert!(!pq_map.contains_key("bash:cvc5"));
    assert!(!pq_split.notes.iter().any(|n| n.contains("--split-bash")));
}
