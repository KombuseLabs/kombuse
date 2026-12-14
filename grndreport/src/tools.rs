//! The `tools` preset: one row per tool name over the selected sessions,
//! with every catalog metric that counts tool calls (calls, errors,
//! denials, retries, repeated calls, non-zero exits, result bytes),
//! computed by the catalog's own definitions over that tool's calls, and
//! how the calls' durations and result sizes spread.
//!
//! Subagents' calls count with the tool they called. Rows are ordered by
//! calls, then by name.

use std::fmt::Write as _;

use serde::Serialize;

use crate::exec_classify::classify_exec_command;
use crate::measure::{Distribution, Measure};
use crate::metrics::{self, Context, Index, Item, Members, MetricDef, CATALOG, METRICS_VERSION};
use crate::model::{Dataset, ToolCall};
use crate::sessions::{self, cell, glossary, md, DatasetInfo, FilterInfo, PricingInfo};
use crate::util::{fmt_int, fmt_ms};

pub const TOOLS_VERSION: &str = "1";

#[derive(Debug, Clone, Serialize)]
pub struct Tools {
    pub tools_version: &'static str,
    pub metrics_version: &'static str,
    pub dataset: DatasetInfo,
    pub filter: FilterInfo,
    pub pricing: Option<PricingInfo>,
    /// The catalog entries of the metrics in each row: those over tool calls.
    pub metrics: Vec<MetricDef>,
    /// Over every tool call of the selected sessions.
    pub totals: std::collections::BTreeMap<&'static str, Option<Measure>>,
    /// Tools before `top`.
    pub tools_total: usize,
    pub rows: Vec<ToolRow>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolRow {
    pub tool: String,
    /// grindstone's category of the tool (`exec`, `edit`, `read`, ...).
    pub category: String,
    /// Metric id to value, over this tool's calls; null where the dataset
    /// cannot know it.
    pub metrics: std::collections::BTreeMap<&'static str, Option<Measure>>,
    /// Call to result, over the calls with a result.
    pub duration_ms: Distribution,
    pub duration_ms_total: Measure,
    /// The results' sizes as the transcript holds them.
    pub result_bytes: Distribution,
}

/// The metrics a tool row holds: every catalog metric over tool calls.
pub fn tool_metrics() -> Vec<&'static MetricDef> {
    CATALOG
        .iter()
        .filter(|d| d.item == Item::ToolCall)
        .collect()
}

/// One row per tool name over the members' tool calls.
pub fn rows(m: &Members, cx: &Context) -> Vec<ToolRow> {
    rows_with_split(m, cx, false).0
}

/// One row per tool name, optionally splitting `exec` tool calls by classified
/// shell subcommand (`<tool>:<class>`) when `ToolCall.command` is populated.
/// Returns `(rows, had_exec_commands)` so callers can report when `--split-bash`
/// had no `tool_inputs` commands to split on.
pub fn rows_with_split(m: &Members, cx: &Context, split_bash: bool) -> (Vec<ToolRow>, bool) {
    let has_exec_commands = split_bash
        && m.tool_calls
            .iter()
            .any(|t| t.tool_category == "exec" && t.command.is_some());
    let mut by: std::collections::BTreeMap<String, Vec<&ToolCall>> = Default::default();
    for t in &m.tool_calls {
        let key = if has_exec_commands && t.tool_category == "exec" {
            match t.command.as_deref() {
                Some(cmd) => format!("{}:{}", t.tool_name, classify_exec_command(cmd).as_str()),
                None => format!("{}:unknown", t.tool_name),
            }
        } else {
            t.tool_name.clone()
        };
        by.entry(key).or_default().push(t);
    }
    let defs = tool_metrics();
    let mut rows: Vec<ToolRow> = by
        .into_iter()
        .map(|(tool, calls)| {
            let only = Members {
                tool_calls: calls.clone(),
                ..Default::default()
            };
            ToolRow {
                tool,
                category: calls[0].tool_category.clone(),
                metrics: defs
                    .iter()
                    .map(|d| (d.id, metrics::compute(d, &only, cx)))
                    .collect(),
                duration_ms: Distribution::of(
                    calls.iter().map(|t| t.duration_ms.map(|d| d as f64)),
                ),
                duration_ms_total: Measure::sum(
                    calls.iter().map(|t| t.duration_ms.map(|d| d as f64)),
                ),
                result_bytes: Distribution::of(calls.iter().map(|t| Some(t.result_bytes as f64))),
            }
        })
        .collect();
    let calls = |r: &ToolRow| {
        r.metrics
            .get("tool_calls")
            .copied()
            .flatten()
            .and_then(|m| m.value())
            .unwrap_or(0.0)
    };
    rows.sort_by(|a, b| {
        calls(b)
            .total_cmp(&calls(a))
            .then_with(|| a.tool.cmp(&b.tool))
    });
    (rows, has_exec_commands)
}

pub fn table(ds: &Dataset, opts: &sessions::Options) -> Result<Tools, String> {
    table_with_split(ds, opts, false)
}

pub fn table_with_split(
    ds: &Dataset,
    opts: &sessions::Options,
    split_bash: bool,
) -> Result<Tools, String> {
    let defs = tool_metrics();
    let mut so = opts.clone();
    so.metrics = defs.iter().map(|d| d.id.to_string()).collect();
    so.sort = None;
    so.top = None;
    let mut t = sessions::table(ds, &so)?;
    let idx = Index::new(ds);
    let cx = Context {
        pricing: so.pricing.as_ref(),
        columns: &ds.columns,
    };
    let m = idx.members(ds.sessions.iter().map(|s| s.session_id.as_str()));
    let (mut rows, had_exec_commands) = rows_with_split(&m, &cx, split_bash);
    if split_bash && !had_exec_commands {
        t.notes.push(
            "--split-bash requested, but no shell commands were loaded from tool_inputs \
             (re-scan with `grindstone scan --include-text`); shell calls remain grouped."
                .to_string(),
        );
    }
    let tools_total = rows.len();
    if let Some(n) = opts.top {
        rows.truncate(n);
    }
    Ok(Tools {
        tools_version: TOOLS_VERSION,
        metrics_version: METRICS_VERSION,
        dataset: t.dataset,
        filter: t.filter,
        pricing: t.pricing,
        metrics: t.metrics,
        totals: t.totals,
        tools_total,
        rows,
        notes: t.notes,
    })
}

pub fn render_json(t: &Tools) -> String {
    serde_json::to_string_pretty(t).expect("tools serialize") + "\n"
}

fn ms(v: Option<f64>) -> String {
    v.map(|v| fmt_ms(v as i64))
        .unwrap_or_else(|| "no data".into())
}

/// A Markdown digest for an agent: the glossary, then one table of counts
/// and one of durations and result sizes.
pub fn render_markdown(t: &Tools) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "# grindstone tools\n");
    let _ = writeln!(
        o,
        "Dataset `{}` ({}, schema {}), {} session(s) selected, {} of {} tool(s); tools {}, \
         metrics {}.\n",
        t.dataset.dir,
        t.dataset.generator,
        t.dataset.schema_version,
        t.filter.sessions_selected,
        t.rows.len(),
        t.tools_total,
        t.tools_version,
        t.metrics_version
    );
    o.push_str(&glossary(&t.metrics, ""));
    let mut head = vec!["tool", "category"];
    head.extend(t.metrics.iter().map(|d| d.id));
    let _ = writeln!(o, "## Counts\n");
    let _ = writeln!(o, "| {} |", head.join(" | "));
    let _ = writeln!(o, "|{}", " --- |".repeat(head.len()));
    for r in &t.rows {
        let mut cells = vec![md(&r.tool), r.category.clone()];
        cells.extend(
            t.metrics
                .iter()
                .map(|d| cell(d, r.metrics.get(d.id).copied().flatten(), "")),
        );
        let _ = writeln!(o, "| {} |", cells.join(" | "));
    }
    let _ = writeln!(o, "\n## Durations and result sizes\n");
    let _ = writeln!(
        o,
        "| tool | calls with a duration | p50 | p90 | max | total | result p50 | result p90 | result max |"
    );
    let _ = writeln!(o, "|{}", " --- |".repeat(9));
    for r in &t.rows {
        let d = &r.duration_ms;
        let b = &r.result_bytes;
        let bytes = |v: Option<f64>| {
            v.map(|v| fmt_int(v as i64))
                .unwrap_or_else(|| "no data".into())
        };
        let _ = writeln!(
            o,
            "| {} | {} of {} | {} | {} | {} | {} | {} | {} | {} |",
            md(&r.tool),
            d.n,
            d.of,
            ms(d.p50),
            ms(d.p90),
            ms(d.max),
            ms(r.duration_ms_total.value()),
            bytes(b.p50),
            bytes(b.p90),
            bytes(b.max)
        );
    }
    if !t.notes.is_empty() {
        let _ = writeln!(o, "\n## Notes\n");
        for n in &t.notes {
            let _ = writeln!(o, "- {}", md(n));
        }
    }
    o
}
