//! The `sessions` preset: one row per session (or per root thread) with
//! every metric of the catalog, as JSON, as a long-form CSV that
//! `grndreport compare` reads as a side, or as a Markdown table.
//!
//! Grains:
//!
//! - `session`: a grindstone session; a Claude Code transcript with its
//!   subagents, a Codex thread alone.
//! - `root`: Codex child threads together with the thread that spawned
//!   them, up to the first ancestor the (filtered) data holds; the same
//!   units as `compare --rollup`.
//! - `unit`: one transcript file. A Claude Code subagent (`kind`
//!   `subagent` or `workflow-agent`) is a row of its own with its session
//!   as `parent`, and the session's row keeps its own transcript only;
//!   cycles and the declared cost stay with the session's row. The same
//!   units as `compare` without `--rollup`.
//!
//! A row's values are computed over the items of all its member sessions,
//! and so are the totals; nothing adds up rows.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::str::FromStr;

use serde::Serialize;

use crate::analyze::{iso_utc, project_label};
use crate::labels::{LabelSet, Labels};
use crate::measure::Measure;
use crate::metrics::{self, Context, Index, Members, MetricDef, Scope, CATALOG, METRICS_VERSION};
use crate::model::*;
use crate::pricing::Pricing;
use crate::util::{fmt_int, fmt_ms};

pub const SESSIONS_VERSION: &str = "1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Grain {
    Session,
    Root,
    Unit,
}

impl FromStr for Grain {
    type Err = String;
    fn from_str(s: &str) -> Result<Grain, String> {
        match s {
            "session" => Ok(Grain::Session),
            "root" => Ok(Grain::Root),
            "unit" => Ok(Grain::Unit),
            _ => Err(format!("grain {s:?}: want session, root or unit")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub dataset_dir: String,
    pub grain: Grain,
    /// Metric ids to compute; empty for the whole catalog.
    pub metrics: Vec<String>,
    pub pricing: Option<Pricing>,
    /// Order rows by this metric, highest first (unknown values last);
    /// None keeps start time order.
    pub sort: Option<String>,
    /// Keep only the first N rows (after sorting); totals still cover all.
    pub top: Option<usize>,
    pub filter_from: Option<i64>,
    pub filter_to: Option<i64>,
    pub filter_projects: Vec<String>,
    /// Labels attached to the rows (`labels`); empty for none.
    pub labels: Labels,
}

#[derive(Debug, Clone, Serialize)]
pub struct Table {
    pub sessions_version: &'static str,
    pub metrics_version: &'static str,
    pub grain: Grain,
    pub dataset: DatasetInfo,
    pub filter: FilterInfo,
    pub pricing: Option<PricingInfo>,
    /// The catalog entries of the metrics computed, in catalog order.
    pub metrics: Vec<MetricDef>,
    /// Over every selected session, also those `top` leaves out.
    pub totals: BTreeMap<&'static str, Option<Measure>>,
    /// Rows the grain yields before `top`.
    pub rows_total: usize,
    pub rows: Vec<Row>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DatasetInfo {
    pub dir: String,
    pub generator: String,
    pub schema_version: String,
    pub generated_at: String,
    pub coverage_start: Option<String>,
    pub coverage_end: Option<String>,
    pub idle_threshold_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FilterInfo {
    pub from: Option<String>,
    pub to: Option<String>,
    pub projects: Vec<String>,
    pub sessions_selected: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PricingInfo {
    pub version: String,
    pub currency: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    /// The session id (Claude Code: the main transcript's stem; Codex: the
    /// thread id), at grain `root` that of the root, at grain `unit` a
    /// subagent transcript's stem (`agent-<id>`).
    pub unit: String,
    pub provider: String,
    /// `main`, `subagent` or `workflow-agent` (Claude Code), `thread` or
    /// `child-thread` (Codex).
    pub kind: &'static str,
    pub parent: Option<String>,
    /// A subagent's type, as its meta file names it.
    pub agent_type: Option<String>,
    pub project: String,
    pub project_label: String,
    pub git_branch: Option<String>,
    pub entrypoint: Option<String>,
    pub cli_version: Option<String>,
    pub models: Vec<String>,
    pub start: String,
    pub end: String,
    pub is_complete: bool,
    /// The sessions the row's values cover (more than one at grain `root`;
    /// at grain `unit`, the session the transcript belongs to).
    pub sessions: Vec<String>,
    /// Labels from the label files that match the row (see `labels`).
    pub labels: LabelSet,
    /// Metric id to value; null where the dataset cannot know it.
    pub metrics: BTreeMap<&'static str, Option<Measure>>,
    /// What the row's values cover, so that groups of rows are computed
    /// over their items (`cohorts`).
    #[serde(skip)]
    pub parts: Vec<Part>,
}

/// A session, or a part of one, that a row covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// The session with all its transcripts.
    Session(String),
    /// Its own transcript.
    Own(String),
    /// One subagent transcript: session id, unit.
    Subagent(String, String),
}

/// The items of these parts.
pub fn members<'a>(idx: &Index<'a>, parts: &[Part]) -> Members<'a> {
    let v: Vec<(&str, Scope<'a>)> = parts
        .iter()
        .filter_map(|p| {
            Some(match p {
                Part::Session(s) => (s.as_str(), Scope::Session),
                Part::Own(s) => (s.as_str(), Scope::Own),
                Part::Subagent(s, u) => (s.as_str(), Scope::Subagent(idx.unit_ref(s, u)?)),
            })
        })
        .collect();
    idx.parts(&v)
}

fn kind(s: &Session, grain: Grain) -> &'static str {
    match (s.agent.as_str(), grain, &s.parent_session_id) {
        ("codex" | "antigravity" | "kai", Grain::Session | Grain::Unit, Some(_)) => "child-thread",
        ("codex" | "antigravity" | "kai", _, _) => "thread",
        _ => "main",
    }
}

/// Each session's root: its parent's root while the parent is in the data.
fn roots(ds: &Dataset) -> HashMap<&str, &str> {
    let parent: HashMap<&str, &str> = ds
        .sessions
        .iter()
        .filter_map(|s| Some((s.session_id.as_str(), s.parent_session_id.as_deref()?)))
        .collect();
    let known: BTreeSet<&str> = ds.sessions.iter().map(|s| s.session_id.as_str()).collect();
    let mut out = HashMap::new();
    for s in &ds.sessions {
        let mut cur = s.session_id.as_str();
        let mut seen = BTreeSet::from([cur]);
        while let Some(p) = parent.get(cur).copied() {
            if !known.contains(p) || !seen.insert(p) {
                break;
            }
            cur = p;
        }
        out.insert(s.session_id.as_str(), cur);
    }
    out
}

pub fn table(ds: &Dataset, opts: &Options) -> Result<Table, String> {
    let defs: Vec<&'static MetricDef> = if opts.metrics.is_empty() {
        CATALOG
            .iter()
            .filter(|d| d.id != "cost_priced" || opts.pricing.is_some())
            .collect()
    } else {
        let want: BTreeSet<&str> = opts.metrics.iter().map(String::as_str).collect();
        for id in &want {
            if metrics::lookup(id).is_none() {
                return Err(format!(
                    "unknown metric {id:?}; the catalog has {}",
                    CATALOG.iter().map(|d| d.id).collect::<Vec<_>>().join(", ")
                ));
            }
        }
        CATALOG.iter().filter(|d| want.contains(d.id)).collect()
    };
    if let Some(s) = &opts.sort {
        if !defs.iter().any(|d| d.id == s) {
            return Err(format!("--sort {s:?} is not among the metrics computed"));
        }
    }
    let idx = Index::new(ds);
    let cx = Context {
        pricing: opts.pricing.as_ref(),
        columns: &ds.columns,
    };
    let values_of = |m: &Members| -> BTreeMap<&'static str, Option<Measure>> {
        defs.iter()
            .map(|d| (d.id, metrics::compute(d, m, &cx)))
            .collect()
    };
    let values = |ids: &[&str]| values_of(&idx.members(ids.iter().copied()));

    // Group sessions into rows, in start order (the dataset's order).
    let mut groups: Vec<(&Session, Vec<&Session>)> = Vec::new();
    match opts.grain {
        Grain::Session | Grain::Unit => groups.extend(ds.sessions.iter().map(|s| (s, vec![s]))),
        Grain::Root => {
            let roots = roots(ds);
            let mut at: HashMap<&str, usize> = HashMap::new();
            for s in &ds.sessions {
                let root = roots[s.session_id.as_str()];
                let i = *at.entry(root).or_insert_with(|| {
                    groups.push((idx.session(root).expect("root is in the data"), vec![]));
                    groups.len() - 1
                });
                groups[i].1.push(s);
            }
        }
    }

    if opts.grain == Grain::Unit {
        let rows = unit_rows(ds, &idx, &values_of, &opts.labels);
        let totals = values(&all_ids(ds));
        return finish(ds, opts, defs, rows, totals);
    }
    let rows: Vec<Row> = groups
        .into_iter()
        .map(|(head, members)| {
            let ids: Vec<&str> = members.iter().map(|s| s.session_id.as_str()).collect();
            let models: BTreeSet<&String> = members.iter().flat_map(|s| &s.models).collect();
            Row {
                unit: head.session_id.clone(),
                provider: head.agent.clone(),
                kind: kind(head, opts.grain),
                parent: match opts.grain {
                    Grain::Root => None,
                    _ => head.parent_session_id.clone(),
                },
                agent_type: None,
                project: head.project.clone(),
                project_label: project_label(&head.agent, &head.project, head.cwd.as_deref()),
                git_branch: head.git_branch.clone(),
                entrypoint: head.entrypoint.clone(),
                cli_version: head.cli_version.clone(),
                models: models.into_iter().cloned().collect(),
                start: iso_utc(members.iter().map(|s| s.start_ts).min().unwrap_or(0)),
                end: iso_utc(members.iter().map(|s| s.end_ts).max().unwrap_or(0)),
                is_complete: members.iter().all(|s| s.is_complete),
                labels: opts
                    .labels
                    .of(&head.project, head.cwd.as_deref(), &head.session_id, None),
                metrics: values(&ids),
                parts: ids.iter().map(|i| Part::Session(i.to_string())).collect(),
                sessions: ids.into_iter().map(String::from).collect(),
            }
        })
        .collect();

    let totals = values(&all_ids(ds));
    finish(ds, opts, defs, rows, totals)
}

fn all_ids(ds: &Dataset) -> Vec<&str> {
    ds.sessions.iter().map(|s| s.session_id.as_str()).collect()
}

type Values = BTreeMap<&'static str, Option<Measure>>;

/// Grain `unit`: per session its own transcript's row, then a row per
/// subagent transcript (from the subagents table and the units its rows
/// carry), ordered by start.
fn unit_rows<'a>(
    ds: &'a Dataset,
    idx: &Index<'a>,
    values_of: &dyn Fn(&Members) -> Values,
    labels: &Labels,
) -> Vec<Row> {
    let mut units: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let seen = ds
        .api_calls
        .iter()
        .map(|r| (r.session_id.as_str(), r.unit.as_deref()))
        .chain(
            ds.tool_calls
                .iter()
                .map(|r| (r.session_id.as_str(), r.unit.as_deref())),
        )
        .chain(
            ds.file_touches
                .iter()
                .map(|r| (r.session_id.as_str(), r.unit.as_deref())),
        )
        .filter_map(|(s, u)| Some((s, u?)))
        .chain(
            ds.subagents
                .iter()
                .map(|a| (a.session_id.as_str(), a.unit.as_str())),
        );
    for (s, u) in seen {
        units.entry(s).or_default().insert(u);
    }
    let models = |m: &Members| -> Vec<String> {
        let v: BTreeSet<&str> = m.api_calls.iter().map(|a| a.model.as_str()).collect();
        v.into_iter().map(String::from).collect()
    };
    let iso = |t: Option<i64>, or: i64| iso_utc(t.unwrap_or(or));
    let mut rows = Vec::new();
    for s in &ds.sessions {
        let sid = s.session_id.as_str();
        let m = idx.parts(&[(sid, Scope::Own)]);
        let base = Row {
            unit: s.session_id.clone(),
            provider: s.agent.clone(),
            kind: kind(s, Grain::Unit),
            parent: s.parent_session_id.clone(),
            agent_type: None,
            project: s.project.clone(),
            project_label: project_label(&s.agent, &s.project, s.cwd.as_deref()),
            git_branch: s.git_branch.clone(),
            entrypoint: s.entrypoint.clone(),
            cli_version: s.cli_version.clone(),
            models: models(&m),
            start: iso_utc(s.start_ts),
            end: iso_utc(s.end_ts),
            is_complete: s.is_complete,
            sessions: vec![s.session_id.clone()],
            labels: labels.of(&s.project, s.cwd.as_deref(), sid, Some(sid)),
            metrics: values_of(&m),
            parts: vec![Part::Own(s.session_id.clone())],
        };
        let mut subs: Vec<(Option<i64>, &str, Members)> = units
            .get(sid)
            .into_iter()
            .flatten()
            .map(|u| {
                let m = idx.parts(&[(sid, Scope::Subagent(u))]);
                (m.spans.first().and_then(|p| p.start_ts), *u, m)
            })
            .collect();
        subs.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let sub_rows: Vec<Row> = subs
            .into_iter()
            .map(|(_, u, m)| {
                let a = idx.subagent(sid, u);
                let span = m.spans.first();
                Row {
                    unit: u.to_string(),
                    kind: if a.is_some_and(|a| a.workflow.is_some()) {
                        "workflow-agent"
                    } else {
                        "subagent"
                    },
                    parent: Some(s.session_id.clone()),
                    agent_type: a.and_then(|a| a.agent_type.clone()),
                    models: models(&m),
                    start: iso(span.and_then(|p| p.start_ts), s.start_ts),
                    end: iso(span.and_then(|p| p.end_ts), s.end_ts),
                    labels: labels.of(&s.project, s.cwd.as_deref(), sid, Some(u)),
                    metrics: values_of(&m),
                    parts: vec![Part::Subagent(s.session_id.clone(), u.to_string())],
                    ..base.clone()
                }
            })
            .collect();
        rows.push(base);
        rows.extend(sub_rows);
    }
    rows
}

fn finish(
    ds: &Dataset,
    opts: &Options,
    defs: Vec<&'static MetricDef>,
    mut rows: Vec<Row>,
    totals: Values,
) -> Result<Table, String> {
    if let Some(key) = &opts.sort {
        let v = |r: &Row| {
            r.metrics
                .get(key.as_str())
                .copied()
                .flatten()
                .and_then(|m| m.value())
        };
        rows.sort_by(|a, b| match (v(a), v(b)) {
            (Some(x), Some(y)) => y.total_cmp(&x),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
    }
    let rows_total = rows.len();
    if let Some(n) = opts.top {
        rows.truncate(n);
    }

    let m = &ds.manifest;
    let mut notes = Vec::new();
    let live = ds.sessions.iter().filter(|s| !s.is_complete).count();
    if live > 0 {
        notes.push(format!(
            "{live} session(s) still growing when scanned; their values will change"
        ));
    }
    if let Some(p) = &opts.pricing {
        let unpriced: BTreeSet<&str> = ds
            .api_calls
            .iter()
            .filter(|a| p.price_for(&a.model).is_none())
            .map(|a| a.model.as_str())
            .collect();
        if !unpriced.is_empty() {
            notes.push(format!(
                "models without a price, left out of cost_priced: {}",
                unpriced.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    for d in &defs {
        if totals.get(d.id).is_some_and(Option::is_none) {
            notes.push(if d.mark == metrics::Mark::Priced && opts.pricing.is_none() {
                format!("{}: needs a price table (--pricing)", d.id)
            } else {
                format!(
                    "{}: the dataset's files lack a column it needs; rescan with a current grindstone",
                    d.id
                )
            });
        }
    }
    notes.extend(ds.warnings.iter().cloned());

    Ok(Table {
        sessions_version: SESSIONS_VERSION,
        metrics_version: METRICS_VERSION,
        grain: opts.grain,
        dataset: DatasetInfo {
            dir: opts.dataset_dir.clone(),
            generator: format!("{} {}", m.generator.name, m.generator.version),
            schema_version: m.schema_version.clone(),
            generated_at: m.generated_at.clone(),
            coverage_start: m.coverage.start.clone(),
            coverage_end: m.coverage.end.clone(),
            idle_threshold_ms: m.config.idle_threshold_ms,
        },
        filter: FilterInfo {
            from: opts.filter_from.map(iso_utc),
            to: opts.filter_to.map(iso_utc),
            projects: opts.filter_projects.clone(),
            sessions_selected: ds.sessions.len(),
        },
        pricing: opts.pricing.as_ref().map(|p| PricingInfo {
            version: p.version.clone(),
            currency: p.currency.clone(),
        }),
        metrics: defs.into_iter().copied().collect(),
        totals,
        rows_total,
        rows,
        notes,
    })
}

pub fn render_json(t: &Table) -> String {
    serde_json::to_string_pretty(t).expect("table serializes") + "\n"
}

/// A number without a trailing `.0` for whole values.
fn num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn csv(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// One value of the long form.
#[derive(Debug, Clone, PartialEq)]
pub struct LongRow<'t> {
    pub provider: &'t str,
    pub unit: &'t str,
    pub kind: &'static str,
    pub parent: Option<&'t str>,
    /// The row's labels as `key=value`, joined by `;`; None without labels.
    pub tag: Option<String>,
    pub metric: &'static str,
    /// None where there is no data or the dataset cannot know the value.
    pub value: Option<f64>,
    /// None (with `of`) where the dataset cannot know the value.
    pub n: Option<u64>,
    pub of: Option<u64>,
    pub mark: &'static str,
}

/// The long form: one value per row and metric, rows in table order.
pub fn long_rows(t: &Table) -> impl Iterator<Item = LongRow<'_>> {
    t.rows.iter().flat_map(move |r| {
        let tag = (!r.labels.is_empty()).then(|| {
            r.labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(";")
        });
        t.metrics.iter().map(move |d| {
            let m = r.metrics.get(d.id).copied().flatten();
            LongRow {
                provider: &r.provider,
                unit: &r.unit,
                kind: r.kind,
                parent: r.parent.as_deref(),
                tag: tag.clone(),
                metric: d.id,
                value: m.and_then(|m| m.value()),
                n: m.map(|m| m.n),
                of: m.map(|m| m.of),
                mark: d.mark.as_str(),
            }
        })
    })
}

/// Long form as CSV: compare's columns `provider, unit, kind, parent, tag,
/// metric, value`, then `n, of, mark`. A value the dataset cannot know has
/// empty `value`, `n` and `of`; a value without data (`n` 0 of more) has an
/// empty `value`.
pub fn render_long(t: &Table) -> String {
    let mut out = String::from("provider,unit,kind,parent,tag,metric,value,n,of,mark\n");
    let opt = |v: Option<u64>| v.map(|v| v.to_string()).unwrap_or_default();
    for l in long_rows(t) {
        let _ = writeln!(
            out,
            "{},{},{},{},{},{},{},{},{},{}",
            csv(l.provider),
            csv(l.unit),
            l.kind,
            csv(l.parent.unwrap_or("")),
            csv(l.tag.as_deref().unwrap_or("")),
            l.metric,
            l.value.map(num).unwrap_or_default(),
            opt(l.n),
            opt(l.of),
            l.mark
        );
    }
    out
}

/// Long form as a Parquet file, the CSV's columns typed: `value` DOUBLE,
/// `n` and `of` BIGINT, the rest VARCHAR, nulls where the CSV is empty.
#[cfg(feature = "duckdb")]
pub fn write_parquet(t: &Table, path: &std::path::Path) -> anyhow::Result<()> {
    let db = crate::read::connect()?;
    db.execute_batch(
        "CREATE TABLE long (provider VARCHAR, unit VARCHAR, kind VARCHAR, parent VARCHAR,
                            tag VARCHAR, metric VARCHAR, value DOUBLE, n BIGINT, of BIGINT,
                            mark VARCHAR)",
    )?;
    {
        let mut app = db.appender("long")?;
        for l in long_rows(t) {
            app.append_row(duckdb::params![
                l.provider,
                l.unit,
                l.kind,
                l.parent,
                l.tag.as_deref(),
                l.metric,
                l.value,
                l.n.map(|v| v as i64),
                l.of.map(|v| v as i64),
                l.mark
            ])?;
        }
        app.flush()?;
    }
    db.execute_batch(&format!(
        "COPY long TO {} (FORMAT parquet)",
        crate::read::lit(&path.display().to_string())
    ))?;
    Ok(())
}

pub(crate) fn cell(d: &MetricDef, m: Option<Measure>, currency: &str) -> String {
    let Some(m) = m else {
        return "n/a".into();
    };
    let Some(v) = m.value() else {
        return "no data".into();
    };
    let s = match d.unit {
        "ms" => fmt_ms(v as i64),
        "usd" => format!("{v:.2} USD"),
        "currency" => format!("{v:.2} {currency}"),
        _ => fmt_int(v as i64),
    };
    if m.complete() {
        s
    } else {
        format!("{s} ({} of {})", m.n, m.of)
    }
}

pub(crate) fn md(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

/// The Markdown glossary of these metrics, with the marks explained.
pub(crate) fn glossary(metrics: &[MetricDef], currency: &str) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "## Metrics\n");
    let _ = writeln!(o, "| metric | unit | per | how | definition |");
    let _ = writeln!(o, "| --- | --- | --- | --- | --- |");
    for d in metrics {
        let _ = writeln!(
            o,
            "| `{}` | {} | {} | {} | {} |",
            d.id,
            if d.unit == "currency" {
                currency
            } else {
                d.unit
            },
            d.item.as_str(),
            d.mark.as_str(),
            md(d.definition)
        );
    }
    let _ = writeln!(
        o,
        "\n`n/a`: the dataset cannot know the value. `no data`: none of the items holds \
         one. `(n of m)`: a value over n of the m items it should cover.\n"
    );
    o
}

/// A Markdown digest for an agent: what was read, the metric glossary, the
/// totals and the rows.
pub fn render_markdown(t: &Table) -> String {
    let currency = t
        .pricing
        .as_ref()
        .map(|p| p.currency.as_str())
        .unwrap_or("");
    let mut o = String::new();
    let _ = writeln!(o, "# grindstone sessions\n");
    let _ = writeln!(
        o,
        "Dataset `{}` ({}, schema {}), grain `{}`, {} of {} row(s), {} session(s) selected; \
         sessions {}, metrics {}.\n",
        t.dataset.dir,
        t.dataset.generator,
        t.dataset.schema_version,
        serde_json::to_value(t.grain)
            .unwrap()
            .as_str()
            .unwrap_or(""),
        t.rows.len(),
        t.rows_total,
        t.filter.sessions_selected,
        t.sessions_version,
        t.metrics_version
    );
    o.push_str(&glossary(&t.metrics, currency));
    let _ = writeln!(o, "## Totals\n");
    let _ = writeln!(o, "| metric | value |");
    let _ = writeln!(o, "| --- | --- |");
    for d in &t.metrics {
        let _ = writeln!(
            o,
            "| `{}` | {} |",
            d.id,
            cell(d, t.totals.get(d.id).copied().flatten(), currency)
        );
    }
    let _ = writeln!(o, "\n## Rows\n");
    let mut head = vec!["unit", "provider", "kind", "project", "start"];
    head.extend(t.metrics.iter().map(|d| d.id));
    let _ = writeln!(o, "| {} |", head.join(" | "));
    let _ = writeln!(o, "|{}", " --- |".repeat(head.len()));
    for r in &t.rows {
        let mut cells = vec![
            format!("`{}`", r.unit),
            r.provider.clone(),
            r.kind.to_string(),
            md(&r.project_label),
            r.start.clone(),
        ];
        cells.extend(
            t.metrics
                .iter()
                .map(|d| cell(d, r.metrics.get(d.id).copied().flatten(), currency)),
        );
        let _ = writeln!(o, "| {} |", cells.join(" | "));
    }
    if !t.notes.is_empty() {
        let _ = writeln!(o, "\n## Notes\n");
        for n in &t.notes {
            let _ = writeln!(o, "- {}", md(n));
        }
    }
    o
}
