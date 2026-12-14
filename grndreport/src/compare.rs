//! Compares derived values between two sources, unit by unit.
//!
//! Both sides are reduced to the same long form, one row per value:
//!
//! | column   | meaning |
//! | -------- | ------- |
//! | provider | `claude-code` or `codex` |
//! | unit     | what both sides can name: a Claude Code transcript file by its stem (the session id, or `agent-<id>` for a subagent), a Codex thread by its id |
//! | kind     | `main`, `subagent`, `workflow-agent`, `thread`, `child-thread`, ... |
//! | parent   | the unit a subagent or child thread belongs to, if any |
//! | tag      | an optional label the summary breaks one-sided units down by |
//! | metric   | `requests`, `input_total`, `output`, `tool_calls`, ... |
//! | value    | a number, or null when the side does not know it |
//!
//! A grindstone dataset is a built-in source ([`grindstone_units`]), and so
//! is a long-form file (`grndreport sessions -f long`). Any other analytics
//! joins through a SQL file that leaves a view or table named `units` with
//! those columns; earlier statements may `ATTACH` or
//! `LOAD`, and `${name}` is replaced by `--var name=value`, so the file
//! holds no machine-specific paths. Units that share a key on one side are
//! summed and counted (`merged`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use duckdb::Connection;
use serde::Serialize;

use crate::read::{connect, lit, walk_parquet};

pub const COMPARE_VERSION: &str = "1";

/// Metrics a grindstone dataset yields, in report order.
pub const METRICS: &[&str] = &[
    "requests",
    "input_total",
    "input_uncached",
    "cache_read",
    "cache_write",
    "output",
    "reasoning",
    "tool_calls",
    "tool_errors",
];

#[derive(Debug, Clone)]
pub enum Source {
    /// One or more grindstone dataset directories read as one.
    Grindstone(Vec<PathBuf>),
    /// A SQL file that leaves a `units` view.
    Sql(PathBuf),
    /// A long-form file with those columns: `.csv` with a header (as
    /// `grndreport sessions -f long` writes it; empty fields are null) or
    /// `.parquet`. Other columns are ignored.
    Long(PathBuf),
}

impl Source {
    pub fn describe(&self) -> String {
        match self {
            Source::Grindstone(d) => format!(
                "grindstone {}",
                d.iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Source::Sql(p) => format!("sql {}", p.display()),
            Source::Long(p) => format!("long {}", p.display()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub left: Source,
    pub right: Source,
    pub left_label: String,
    pub right_label: String,
    pub vars: BTreeMap<String, String>,
    /// Compare at the parent level: subagents and child threads count
    /// towards the unit they belong to.
    pub rollup: bool,
    /// Units listed per metric among the largest differences.
    pub top: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompareReport {
    pub compare_version: String,
    pub left: Side,
    pub right: Side,
    pub rollup: bool,
    pub providers: Vec<ProviderSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Side {
    pub label: String,
    pub source: String,
    pub units: i64,
    /// Keys that more than one source unit mapped to (summed).
    pub merged: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderSummary {
    pub provider: String,
    pub units_both: i64,
    pub units_left_only: i64,
    pub units_right_only: i64,
    pub left_only: Vec<Bucket>,
    pub right_only: Vec<Bucket>,
    pub metrics: Vec<MetricSummary>,
}

/// One-sided units by kind and tag.
#[derive(Debug, Clone, Serialize)]
pub struct Bucket {
    pub kind: String,
    pub tag: Option<String>,
    pub units: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricSummary {
    pub metric: String,
    /// Units present on both sides with a value on both.
    pub compared: i64,
    pub equal: i64,
    pub left_higher: i64,
    pub right_higher: i64,
    /// Units present on both sides, the value known on one only.
    pub value_left_only: i64,
    pub value_right_only: i64,
    /// Sums over the compared units.
    pub left: f64,
    pub right: f64,
    /// Sums over every unit of the side.
    pub left_all: f64,
    pub right_all: f64,
    /// The compared units by kind (and tag), where they differ.
    pub by_kind: Vec<KindDiff>,
    pub top: Vec<UnitDiff>,
}

#[derive(Debug, Clone, Serialize)]
pub struct KindDiff {
    pub kind: String,
    pub tag: Option<String>,
    pub compared: i64,
    pub differ: i64,
    pub left: f64,
    pub right: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnitDiff {
    pub unit: String,
    pub kind: String,
    pub tag: Option<String>,
    pub left: f64,
    pub right: f64,
}

fn files_sql(dirs: &[PathBuf], table: &str) -> Option<String> {
    let files: Vec<String> = dirs
        .iter()
        .flat_map(|d| walk_parquet(&d.join("facts").join(table)))
        .map(|p| lit(&p.display().to_string()))
        .collect();
    (!files.is_empty()).then(|| {
        format!(
            "read_parquet([{}], union_by_name = true, hive_partitioning = false)",
            files.join(",")
        )
    })
}

fn columns(db: &Connection, rel: &str) -> Result<Vec<String>> {
    let mut stmt = db.prepare(&format!(
        "SELECT column_name FROM (DESCRIBE SELECT * FROM {rel})"
    ))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<duckdb::Result<_>>()?)
}

/// The units of grindstone datasets: one per transcript file (Claude Code)
/// or thread (Codex), with usage summed from `api_calls` and tool counts from
/// `tool_calls`, located by each row's `source_path`.
pub fn grindstone_units(db: &Connection, dirs: &[PathBuf], view: &str) -> Result<()> {
    let sessions = files_sql(dirs, "sessions").context("the dataset has no sessions table")?;
    let cols = columns(db, &sessions)?;
    let agent = if cols.iter().any(|c| c == "agent") {
        "CAST(agent AS VARCHAR)"
    } else {
        "'claude-code'"
    };
    let parent = if cols.iter().any(|c| c == "parent_session_id") {
        "parent_session_id"
    } else {
        "CAST(NULL AS VARCHAR)"
    };
    let api = files_sql(dirs, "api_calls");
    if let Some(api) = &api {
        if !columns(db, api)?.iter().any(|c| c == "source_path") {
            bail!("api_calls have no source_path (grindstone < 1.1); rescan with a current grindstone");
        }
    }
    db.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE gs_sessions AS
           SELECT CAST(session_id AS VARCHAR) AS session_id, {agent} AS provider,
                  CAST({parent} AS VARCHAR) AS parent
           FROM {sessions};"
    ))?;
    // A row's unit: Claude Code rows by their transcript file; Codex,
    // Antigravity, and Kai rows by their session id. Rows of a session without a
    // session row (no timestamps) count as Claude Code.
    let unit_of = |rel: &str, extra: &str| -> String {
        format!(
            "SELECT CAST(r.session_id AS VARCHAR) AS session_id,
                    coalesce(s.provider, 'claude-code') AS provider,
                    CASE WHEN coalesce(s.provider, 'claude-code') IN ('codex', 'antigravity', 'kai')
                         THEN CAST(r.session_id AS VARCHAR)
                         ELSE regexp_replace(regexp_extract(CAST(r.source_path AS VARCHAR), '[^/]+$'),
                                             '\\.jsonl(\\.zst)?$', '') END AS unit,
                    CAST(r.source_path AS VARCHAR) AS source_path {extra}
             FROM {rel} r LEFT JOIN gs_sessions s ON s.session_id = CAST(r.session_id AS VARCHAR)"
        )
    };
    let api_rows = match &api {
        Some(rel) => unit_of(
            rel,
            ", input_tokens, cache_read_tokens, cache_write_tokens, output_tokens, thinking_tokens",
        ),
        None => "SELECT NULL::VARCHAR session_id, NULL::VARCHAR provider, NULL::VARCHAR unit, \
                 NULL::VARCHAR source_path, 0 input_tokens, 0 cache_read_tokens, \
                 0 cache_write_tokens, 0 output_tokens, 0 thinking_tokens WHERE false"
            .to_string(),
    };
    let tool_rows = match files_sql(dirs, "tool_calls") {
        Some(rel) => unit_of(&rel, ", is_error"),
        None => "SELECT NULL::VARCHAR session_id, NULL::VARCHAR provider, NULL::VARCHAR unit, \
                 NULL::VARCHAR source_path, false is_error WHERE false"
            .to_string(),
    };
    let sub_units = match files_sql(dirs, "subagents") {
        Some(rel) => format!(
            "SELECT 'claude-code' AS provider,
                    regexp_replace(regexp_extract(CAST(source_path AS VARCHAR), '[^/]+$'),
                                   '\\.jsonl(\\.zst)?$', '') AS unit,
                    CAST(session_id AS VARCHAR) AS parent, CAST(source_path AS VARCHAR) AS source_path
             FROM {rel}"
        ),
        None => "SELECT NULL::VARCHAR provider, NULL::VARCHAR unit, NULL::VARCHAR parent, \
                 NULL::VARCHAR source_path WHERE false"
            .to_string(),
    };
    db.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE gs_api AS {api_rows};
         CREATE OR REPLACE TEMP TABLE gs_tools AS {tool_rows};
         CREATE OR REPLACE TEMP TABLE gs_units AS
           WITH known AS (
             SELECT provider, session_id AS unit, parent, NULL::VARCHAR AS source_path FROM gs_sessions
             UNION ALL SELECT provider, unit, parent, source_path FROM ({sub_units})
             UNION ALL SELECT provider, unit, CASE WHEN unit <> session_id THEN session_id END, source_path FROM gs_api
             UNION ALL SELECT provider, unit, CASE WHEN unit <> session_id THEN session_id END, source_path FROM gs_tools
           )
            SELECT provider, unit, any_value(parent) AS parent,
                   CASE WHEN provider IN ('codex', 'antigravity', 'kai') THEN
                          CASE WHEN any_value(parent) IS NULL THEN 'thread' ELSE 'child-thread' END
                       WHEN bool_or(source_path LIKE '%/subagents/workflows/%') THEN 'workflow-agent'
                       WHEN bool_or(source_path LIKE '%/subagents/%') THEN 'subagent'
                       ELSE 'main' END AS kind,
                  CASE WHEN bool_or(source_path LIKE '%.zst') THEN 'zst' END AS tag
           FROM known WHERE unit IS NOT NULL GROUP BY provider, unit;
         CREATE OR REPLACE TEMP VIEW {view} AS
           WITH a AS (
             SELECT provider, unit, count(*) AS requests,
                    sum(input_tokens + cache_read_tokens + cache_write_tokens) AS input_total,
                    sum(input_tokens) AS input_uncached, sum(cache_read_tokens) AS cache_read,
                    sum(cache_write_tokens) AS cache_write, sum(output_tokens) AS output,
                    sum(thinking_tokens) AS reasoning
             FROM gs_api GROUP BY ALL),
           t AS (
             SELECT provider, unit, count(*) AS tool_calls, count(*) FILTER (WHERE is_error) AS tool_errors
             FROM gs_tools GROUP BY ALL),
           w AS (
             SELECT u.provider, u.unit, u.kind, u.parent, u.tag,
                    CAST(coalesce(a.requests, 0) AS DOUBLE) AS requests,
                    CAST(coalesce(a.input_total, 0) AS DOUBLE) AS input_total,
                    CAST(coalesce(a.input_uncached, 0) AS DOUBLE) AS input_uncached,
                    CAST(coalesce(a.cache_read, 0) AS DOUBLE) AS cache_read,
                    CAST(coalesce(a.cache_write, 0) AS DOUBLE) AS cache_write,
                    CAST(coalesce(a.output, 0) AS DOUBLE) AS output,
                    CAST(coalesce(a.reasoning, 0) AS DOUBLE) AS reasoning,
                    CAST(coalesce(t.tool_calls, 0) AS DOUBLE) AS tool_calls,
                    CAST(coalesce(t.tool_errors, 0) AS DOUBLE) AS tool_errors
             FROM gs_units u LEFT JOIN a USING (provider, unit) LEFT JOIN t USING (provider, unit))
           SELECT provider, unit, kind, parent, tag, metric, value
           FROM w UNPIVOT (value FOR metric IN ({metrics}));",
        metrics = METRICS.join(", ")
    ))?;
    Ok(())
}

fn load_side(
    db: &Connection,
    source: &Source,
    vars: &BTreeMap<String, String>,
    table: &str,
) -> Result<()> {
    let view = format!("{table}_units");
    match source {
        Source::Grindstone(dirs) => grindstone_units(db, dirs, &view)?,
        Source::Sql(path) => {
            let mut sql = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            for (k, v) in vars {
                sql = sql.replace(&format!("${{{k}}}"), v);
            }
            if let Some(i) = sql.find("${") {
                let name: String = sql[i + 2..].chars().take_while(|c| *c != '}').collect();
                bail!("{} uses ${{{name}}}; pass --var {name}=...", path.display());
            }
            db.execute_batch(&sql)
                .with_context(|| format!("running {}", path.display()))?;
            db.execute_batch(&format!(
                "CREATE OR REPLACE TEMP VIEW {view} AS SELECT * FROM units"
            ))?;
        }
        Source::Long(path) => {
            let file = lit(&path.display().to_string());
            let sql = if path.extension().is_some_and(|e| e == "parquet") {
                format!("CREATE OR REPLACE TEMP VIEW {view} AS SELECT * FROM read_parquet({file})")
            } else {
                format!(
                    "CREATE OR REPLACE TEMP VIEW {view} AS
                       SELECT provider, unit, kind, nullif(parent, '') AS parent,
                              nullif(tag, '') AS tag, metric,
                              CAST(nullif(value, '') AS DOUBLE) AS value
                       FROM read_csv({file}, header = true, all_varchar = true)"
                )
            };
            db.execute_batch(&sql)
                .with_context(|| format!("reading {}", path.display()))?;
        }
    }
    db.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE {table}_raw AS
           SELECT CAST(provider AS VARCHAR) AS provider, CAST(unit AS VARCHAR) AS unit,
                  CAST(kind AS VARCHAR) AS kind, CAST(parent AS VARCHAR) AS parent,
                  CAST(tag AS VARCHAR) AS tag, CAST(metric AS VARCHAR) AS metric,
                  CAST(value AS DOUBLE) AS value
           FROM {view};"
    ))
    .with_context(|| {
        format!("{table}: the source must yield provider, unit, kind, parent, tag, metric, value")
    })?;
    Ok(())
}

/// Collapses a side to one row per (provider, key, metric): the unit, or its
/// parent with `rollup`. The key's kind is that of its main unit when it has
/// one; its tag lists every tag of the units it holds.
fn normalize(db: &Connection, table: &str, rollup: bool) -> Result<()> {
    let key = if rollup {
        "coalesce(parent, unit)"
    } else {
        "unit"
    };
    db.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE {table} AS
           SELECT provider, {key} AS unit, metric, sum(value) AS value
           FROM {table}_raw GROUP BY ALL;
         CREATE OR REPLACE TEMP TABLE {table}_keys AS
           SELECT provider, {key} AS unit,
                  CASE WHEN bool_or(parent IS NULL) THEN min(kind) FILTER (WHERE parent IS NULL)
                       ELSE min(kind) END AS kind,
                  string_agg(DISTINCT tag, ',' ORDER BY tag) AS tag,
                  count(*) > count(DISTINCT (unit, metric)) AS merged
           FROM {table}_raw GROUP BY ALL;"
    ))?;
    Ok(())
}

pub fn compare(opts: &Options) -> Result<CompareReport> {
    let db = connect()?;
    load_side(&db, &opts.left, &opts.vars, "l")?;
    load_side(&db, &opts.right, &opts.vars, "r")?;
    normalize(&db, "l", opts.rollup)?;
    normalize(&db, "r", opts.rollup)?;

    let side = |t: &str, label: &str, source: &Source| -> Result<Side> {
        let (units, merged): (i64, i64) = db.query_row(
            &format!("SELECT count(*), count(*) FILTER (WHERE merged) FROM {t}_keys"),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Side {
            label: label.to_string(),
            source: source.describe(),
            units,
            merged,
        })
    };
    let left = side("l", &opts.left_label, &opts.left)?;
    let right = side("r", &opts.right_label, &opts.right)?;

    db.execute_batch(
        "CREATE OR REPLACE TEMP TABLE keys AS
           SELECT coalesce(l.provider, r.provider) AS provider, coalesce(l.unit, r.unit) AS unit,
                  coalesce(r.kind, l.kind) AS kind, coalesce(l.tag, r.tag) AS ltag, r.tag AS rtag,
                  l.unit IS NOT NULL AS in_l, r.unit IS NOT NULL AS in_r
           FROM l_keys l FULL JOIN r_keys r ON l.provider = r.provider AND l.unit = r.unit;
         CREATE OR REPLACE TEMP TABLE cmp AS
           SELECT k.provider, k.unit, k.kind, coalesce(k.rtag, k.ltag) AS tag, m.metric,
                  lv.value AS lv, rv.value AS rv
           FROM keys k
           CROSS JOIN (SELECT DISTINCT provider, metric FROM l
                       UNION SELECT DISTINCT provider, metric FROM r) m
           LEFT JOIN l lv ON lv.provider = k.provider AND lv.unit = k.unit AND lv.metric = m.metric
           LEFT JOIN r rv ON rv.provider = k.provider AND rv.unit = k.unit AND rv.metric = m.metric
           WHERE m.provider = k.provider AND k.in_l AND k.in_r;",
    )?;

    let mut providers = Vec::new();
    let mut stmt = db.prepare(
        "SELECT provider, count(*) FILTER (WHERE in_l AND in_r), count(*) FILTER (WHERE in_l AND NOT in_r),
                count(*) FILTER (WHERE in_r AND NOT in_l)
         FROM keys GROUP BY provider ORDER BY provider",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    for row in rows {
        let (provider, both, lo, ro): (String, i64, i64, i64) = row?;
        let buckets = |cond: &str, tag: &str| -> Result<Vec<Bucket>> {
            let mut stmt = db.prepare(&format!(
                "SELECT kind, {tag}, count(*) FROM keys WHERE provider = ? AND {cond} \
                 GROUP BY ALL ORDER BY 3 DESC, 1, 2"
            ))?;
            let rows = stmt.query_map([&provider], |r| {
                Ok(Bucket {
                    kind: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    tag: r.get(1)?,
                    units: r.get(2)?,
                })
            })?;
            Ok(rows.collect::<duckdb::Result<_>>()?)
        };
        let left_only = buckets("in_l AND NOT in_r", "ltag")?;
        let right_only = buckets("in_r AND NOT in_l", "rtag")?;
        let mut metrics = Vec::new();
        let mut order: Vec<String> = Vec::new();
        {
            let mut stmt = db.prepare(
                "SELECT DISTINCT metric FROM (SELECT provider, metric FROM l UNION SELECT provider, metric FROM r) \
                 WHERE provider = ?",
            )?;
            let rows = stmt.query_map([&provider], |r| r.get::<_, String>(0))?;
            for m in rows {
                order.push(m?);
            }
        }
        order.sort_by_key(|m| {
            (
                METRICS.iter().position(|x| x == m).unwrap_or(usize::MAX),
                m.clone(),
            )
        });
        for metric in order {
            let (compared, equal, lh, rh, vlo, vro, lsum, rsum): (
                i64,
                i64,
                i64,
                i64,
                i64,
                i64,
                Option<f64>,
                Option<f64>,
            ) = db.query_row(
                "SELECT count(*) FILTER (WHERE lv IS NOT NULL AND rv IS NOT NULL),
                            count(*) FILTER (WHERE lv = rv),
                            count(*) FILTER (WHERE lv > rv),
                            count(*) FILTER (WHERE lv < rv),
                            count(*) FILTER (WHERE lv IS NOT NULL AND rv IS NULL),
                            count(*) FILTER (WHERE lv IS NULL AND rv IS NOT NULL),
                            sum(lv) FILTER (WHERE rv IS NOT NULL),
                            sum(rv) FILTER (WHERE lv IS NOT NULL)
                     FROM cmp WHERE provider = ? AND metric = ?",
                [&provider, &metric],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )?;
            let all = |t: &str| -> Result<f64> {
                Ok(db
                    .query_row(
                        &format!("SELECT sum(value) FROM {t} WHERE provider = ? AND metric = ?"),
                        [&provider, &metric],
                        |r| r.get::<_, Option<f64>>(0),
                    )?
                    .unwrap_or(0.0))
            };
            let mut by_kind = Vec::new();
            {
                let mut stmt = db.prepare(
                    "SELECT kind, tag, count(*), count(*) FILTER (WHERE lv <> rv), sum(lv), sum(rv)
                     FROM cmp WHERE provider = ? AND metric = ? AND lv IS NOT NULL AND rv IS NOT NULL
                     GROUP BY ALL HAVING count(*) FILTER (WHERE lv <> rv) > 0 ORDER BY 4 DESC, 1, 2",
                )?;
                let rows = stmt.query_map([&provider, &metric], |r| {
                    Ok(KindDiff {
                        kind: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        tag: r.get(1)?,
                        compared: r.get(2)?,
                        differ: r.get(3)?,
                        left: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                        right: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
                    })
                })?;
                for k in rows {
                    by_kind.push(k?);
                }
            }
            let mut top = Vec::new();
            {
                let mut stmt = db.prepare(
                    "SELECT unit, kind, tag, lv, rv FROM cmp
                     WHERE provider = ? AND metric = ? AND lv <> rv
                     ORDER BY abs(lv - rv) DESC, unit LIMIT ?",
                )?;
                let rows =
                    stmt.query_map(duckdb::params![&provider, &metric, opts.top as i64], |r| {
                        Ok(UnitDiff {
                            unit: r.get(0)?,
                            kind: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                            tag: r.get(2)?,
                            left: r.get(3)?,
                            right: r.get(4)?,
                        })
                    })?;
                for u in rows {
                    top.push(u?);
                }
            }
            metrics.push(MetricSummary {
                left_all: all("l")?,
                right_all: all("r")?,
                metric,
                compared,
                equal,
                left_higher: lh,
                right_higher: rh,
                value_left_only: vlo,
                value_right_only: vro,
                left: lsum.unwrap_or(0.0),
                right: rsum.unwrap_or(0.0),
                by_kind,
                top,
            });
        }
        providers.push(ProviderSummary {
            provider,
            units_both: both,
            units_left_only: lo,
            units_right_only: ro,
            left_only,
            right_only,
            metrics,
        });
    }
    Ok(CompareReport {
        compare_version: COMPARE_VERSION.to_string(),
        left,
        right,
        rollup: opts.rollup,
        providers,
    })
}

fn num(v: f64) -> String {
    let neg = v < 0.0;
    let s = format!("{:.0}", v.abs());
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

fn pct(l: f64, r: f64) -> String {
    if l == 0.0 {
        return if r == 0.0 { "0%".into() } else { "n/a".into() };
    }
    format!("{:+.2}%", (r - l) / l * 100.0)
}

/// Markdown, for a person or an agent.
pub fn render_markdown(c: &CompareReport) -> String {
    let (l, r) = (&c.left.label, &c.right.label);
    let mut s = String::new();
    s.push_str(&format!("# Comparison: {l} vs {r}\n\n"));
    s.push_str(&format!(
        "- **{l}**: {} — {} units{}\n- **{r}**: {} — {} units{}\n- level: {}\n\n",
        c.left.source,
        num(c.left.units as f64),
        if c.left.merged > 0 {
            format!(", {} keys merged from several units", c.left.merged)
        } else {
            String::new()
        },
        c.right.source,
        num(c.right.units as f64),
        if c.right.merged > 0 {
            format!(", {} keys merged from several units", c.right.merged)
        } else {
            String::new()
        },
        if c.rollup {
            "parent (subagents and child threads count towards their parent)"
        } else {
            "unit (transcript file / thread)"
        }
    ));
    s.push_str("Values are compared only where both sides hold the unit and know the value; ");
    s.push_str(&format!("Δ is ({r} − {l}) / {l} over those units.\n\n"));
    for p in &c.providers {
        s.push_str(&format!("## {}\n\n", p.provider));
        s.push_str(&format!(
            "Units on both sides: {} · only {l}: {} · only {r}: {}\n\n",
            num(p.units_both as f64),
            num(p.units_left_only as f64),
            num(p.units_right_only as f64)
        ));
        for (name, b) in [(l, &p.left_only), (r, &p.right_only)] {
            if b.is_empty() {
                continue;
            }
            let parts: Vec<String> = b
                .iter()
                .map(|x| match &x.tag {
                    Some(t) => format!("{} {} ({t})", num(x.units as f64), x.kind),
                    None => format!("{} {}", num(x.units as f64), x.kind),
                })
                .collect();
            s.push_str(&format!("Only in {name}: {}\n\n", parts.join(", ")));
        }
        s.push_str(&format!(
            "| metric | compared | equal | {l} higher | {r} higher | {l} | {r} | Δ | all {l} | all {r} |\n"
        ));
        s.push_str("|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|\n");
        for m in &p.metrics {
            s.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                m.metric,
                num(m.compared as f64),
                num(m.equal as f64),
                num(m.left_higher as f64),
                num(m.right_higher as f64),
                num(m.left),
                num(m.right),
                pct(m.left, m.right),
                num(m.left_all),
                num(m.right_all)
            ));
        }
        s.push('\n');
        for m in &p.metrics {
            if m.by_kind.is_empty() && m.top.is_empty() {
                continue;
            }
            s.push_str(&format!("### {} — where they differ\n\n", m.metric));
            if m.value_left_only + m.value_right_only > 0 {
                s.push_str(&format!(
                    "Known only to {l}: {} units; only to {r}: {} units.\n\n",
                    num(m.value_left_only as f64),
                    num(m.value_right_only as f64)
                ));
            }
            s.push_str(&format!("| kind | tag | compared | differ | {l} | {r} | Δ |\n|---|---|--:|--:|--:|--:|--:|\n"));
            for k in &m.by_kind {
                s.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | {} |\n",
                    k.kind,
                    k.tag.as_deref().unwrap_or(""),
                    num(k.compared as f64),
                    num(k.differ as f64),
                    num(k.left),
                    num(k.right),
                    pct(k.left, k.right)
                ));
            }
            if !m.top.is_empty() {
                s.push_str(&format!("\nLargest differences:\n\n| unit | kind | tag | {l} | {r} |\n|---|---|---|--:|--:|\n"));
                for u in &m.top {
                    s.push_str(&format!(
                        "| `{}` | {} | {} | {} | {} |\n",
                        u.unit,
                        u.kind,
                        u.tag.as_deref().unwrap_or(""),
                        num(u.left),
                        num(u.right)
                    ));
                }
            }
            s.push('\n');
        }
    }
    s
}
