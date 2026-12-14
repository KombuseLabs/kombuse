//! Reads grindstone datasets through DuckDB.
//!
//! Each fact table is one `read_parquet` over its files, unioned by column
//! name and without hive partitioning (the partition keys are columns
//! already). Columns are selected by name and cast to what the analysis uses
//! (VARCHAR, BIGINT, BOOLEAN, epoch milliseconds, a list as JSON), so
//! dictionary encoding, integer widths and timestamp units never matter. A
//! column no file has reads as null; only `session_id` is required. Several
//! datasets (one per tool, e.g. Claude Code and Codex) read as one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use duckdb::arrow::array::{
    new_null_array, Array, ArrayRef, BooleanArray, Float64Array, Int64Array, StringArray,
};
use duckdb::arrow::compute::cast;
use duckdb::arrow::datatypes::DataType;
use duckdb::Connection;

use crate::model::*;

pub const KV_SCHEMA_VERSION: &str = "grindstone.schema_version";

/// Every `.parquet` file under `dir`, in path order.
pub fn walk_parquet(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return v;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            v.extend(walk_parquet(&p));
        } else if p.extension().is_some_and(|x| x == "parquet") {
            v.push(p);
        }
    }
    v.sort();
    v
}

/// A SQL string literal.
pub fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Files per query. DuckDB holds state for every file a query reads, and
/// grindstone writes one file per session and table, so tables are read in
/// chunks: memory follows the chunk, not the size of the corpus.
const CHUNK: usize = 128;

pub fn connect() -> Result<Connection> {
    let db = Connection::open_in_memory().context("opening an in-memory DuckDB")?;
    // Every file is read once; caching its blocks would only hold memory.
    db.execute_batch("SET enable_external_file_cache = false")?;
    Ok(db)
}

/// One fact table across the datasets: its readable files (in path order),
/// the column name -> DuckDB type of their union, and whether the files
/// differ in shape (datasets mixing schema versions) and must be unioned by
/// column name.
pub struct Table {
    pub name: String,
    pub files: Vec<PathBuf>,
    pub columns: BTreeMap<String, String>,
    pub union: bool,
    /// The oldest `grindstone.schema_version` stamp among the files, as
    /// `(major, minor)`: a dataset re-scanned by a newer grindstone keeps
    /// the files of unchanged sessions as the older one wrote them.
    pub oldest_stamp: Option<(u64, u64)>,
}

impl Table {
    pub fn has(&self, column: &str) -> bool {
        self.columns.contains_key(column)
    }
}

fn list_sql(files: &[PathBuf]) -> String {
    let v: Vec<String> = files
        .iter()
        .map(|p| lit(&p.display().to_string()))
        .collect();
    format!("[{}]", v.join(","))
}

/// How the analysis wants a column.
#[derive(Clone, Copy)]
enum Want {
    Str,
    Int,
    Bool,
    Float,
    List,
}

fn expr(t: &Table, column: &str, want: Want) -> String {
    let Some(ty) = t.columns.get(column) else {
        return match want {
            Want::Int => "CAST(NULL AS BIGINT)",
            Want::Bool => "CAST(NULL AS BOOLEAN)",
            Want::Float => "CAST(NULL AS DOUBLE)",
            Want::Str | Want::List => "CAST(NULL AS VARCHAR)",
        }
        .into();
    };
    let c = format!("\"{column}\"");
    match want {
        Want::Str => format!("CAST({c} AS VARCHAR)"),
        Want::Bool => format!("TRY_CAST({c} AS BOOLEAN)"),
        Want::Float => format!("TRY_CAST({c} AS DOUBLE)"),
        Want::List => format!("CAST(to_json(TRY_CAST({c} AS VARCHAR[])) AS VARCHAR)"),
        Want::Int if ty.starts_with("TIMESTAMP") => format!("epoch_ms({c})"),
        Want::Int => format!("TRY_CAST({c} AS BIGINT)"),
    }
}

fn short(path: &Path, base: &Path) -> String {
    path.strip_prefix(base.parent().unwrap_or(base))
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Per file: its shape (leaf columns with physical and logical type, sorted)
/// and its `grindstone.schema_version`, if it carries one.
fn file_meta(
    db: &Connection,
    files: &[PathBuf],
) -> Result<HashMap<String, (String, Option<String>)>> {
    let list = list_sql(files);
    let mut stmt = db.prepare(&format!(
        "SELECT s.file_name, s.shape, k.v FROM ( \
           SELECT file_name, CAST(list_sort(list(name || ':' || type || ':' || \
                  coalesce(CAST(logical_type AS VARCHAR), ''))) AS VARCHAR) AS shape \
           FROM parquet_schema({list}) WHERE coalesce(num_children, 0) = 0 \
           GROUP BY file_name) s \
         LEFT JOIN ( \
           SELECT file_name, decode(value) AS v FROM parquet_kv_metadata({list}) \
           WHERE decode(key) = {key}) k ON k.file_name = s.file_name",
        key = lit(KV_SCHEMA_VERSION)
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            (r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?),
        ))
    })?;
    Ok(rows.collect::<duckdb::Result<_>>()?)
}

/// Finds the table's files in every dataset, checks their schema stamp and
/// learns the union of their columns. Unreadable files and files without a
/// stamp become warnings; another schema major is fatal.
pub fn open_table(
    db: &Connection,
    dirs: &[PathBuf],
    table: &str,
    warnings: &mut Vec<String>,
) -> Result<Table> {
    open_table_in(db, dirs, Some("facts"), table, warnings)
}

fn open_table_in(
    db: &Connection,
    dirs: &[PathBuf],
    subdir: Option<&str>,
    table: &str,
    warnings: &mut Vec<String>,
) -> Result<Table> {
    let mut found: Vec<(PathBuf, String)> = Vec::new();
    for dir in dirs {
        let base = match subdir {
            Some(sub) => dir.join(sub).join(table),
            None => dir.join(table),
        };
        for p in walk_parquet(&base) {
            let s = short(&p, &base);
            found.push((p, s));
        }
    }
    let mut files = Vec::new();
    let mut shapes = std::collections::BTreeSet::new();
    let mut oldest_stamp: Option<(u64, u64)> = None;
    for chunk in found.chunks(CHUNK) {
        let paths: Vec<PathBuf> = chunk.iter().map(|(p, _)| p.clone()).collect();
        let meta = match file_meta(db, &paths) {
            Ok(m) => m,
            Err(_) => {
                // Some file is not readable as parquet: find it, keep the rest.
                let mut m = HashMap::new();
                for (p, s) in chunk {
                    match file_meta(db, std::slice::from_ref(p)) {
                        Ok(one) => m.extend(one),
                        Err(e) => {
                            warnings.push(format!("{table}: {s}: not readable as parquet: {e}"))
                        }
                    }
                }
                m
            }
        };
        for (p, s) in chunk {
            let Some((shape, stamp)) = meta.get(&p.display().to_string()) else {
                continue;
            };
            match stamp {
                Some(v) => {
                    let major = v.split('.').next().and_then(|m| m.parse::<u64>().ok());
                    if major != Some(SUPPORTED_SCHEMA_MAJOR) {
                        bail!(
                            "{table}: {s} has schema_version {v}; this reader understands major {SUPPORTED_SCHEMA_MAJOR}"
                        );
                    }
                    if let Some(stamp) = schema_minor(v) {
                        oldest_stamp = Some(oldest_stamp.map_or(stamp, |o| o.min(stamp)));
                    }
                }
                None => warnings.push(format!(
                    "{table}: {s} carries no {KV_SCHEMA_VERSION} metadata; read anyway"
                )),
            }
            shapes.insert(shape.clone());
            files.push(p.clone());
        }
    }
    let mut t = Table {
        name: table.to_string(),
        union: shapes.len() > 1,
        files,
        columns: BTreeMap::new(),
        oldest_stamp,
    };
    if t.files.is_empty() {
        return Ok(t);
    }
    // Files of one shape share their columns: the first one tells them.
    let describe = if t.union { &t.files[..] } else { &t.files[..1] };
    let mut stmt = db.prepare(&format!(
        "SELECT column_name, column_type FROM (DESCRIBE SELECT * FROM \
         read_parquet({}, union_by_name = true, hive_partitioning = false))",
        list_sql(describe)
    ))?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (name, ty) = row?;
        t.columns.insert(name, ty);
    }
    if !t.has("session_id") {
        bail!("{table}: its files have no session_id column");
    }
    Ok(t)
}

/// One row of a streamed batch, its columns in the order asked for.
pub struct Row<'a> {
    cols: &'a [ArrayRef],
    i: usize,
}

pub trait FromCol: Sized {
    fn from_col(a: &ArrayRef, i: usize) -> Self;
}

impl FromCol for Option<String> {
    fn from_col(a: &ArrayRef, i: usize) -> Self {
        let a = a.as_any().downcast_ref::<StringArray>()?;
        (!a.is_null(i)).then(|| a.value(i).to_string())
    }
}

impl FromCol for Option<i64> {
    fn from_col(a: &ArrayRef, i: usize) -> Self {
        let a = a.as_any().downcast_ref::<Int64Array>()?;
        (!a.is_null(i)).then(|| a.value(i))
    }
}

impl FromCol for Option<f64> {
    fn from_col(a: &ArrayRef, i: usize) -> Self {
        let a = a.as_any().downcast_ref::<Float64Array>()?;
        (!a.is_null(i)).then(|| a.value(i))
    }
}

impl FromCol for Option<bool> {
    fn from_col(a: &ArrayRef, i: usize) -> Self {
        let a = a.as_any().downcast_ref::<BooleanArray>()?;
        (!a.is_null(i)).then(|| a.value(i))
    }
}

impl Row<'_> {
    pub fn get<I: Into<Col>, T: FromCol>(&self, c: I) -> Result<T> {
        Ok(T::from_col(&self.cols[c.into().0], self.i))
    }
}

/// A column index (so that integer literals infer as one).
pub struct Col(usize);

impl From<usize> for Col {
    fn from(i: usize) -> Col {
        Col(i)
    }
}

/// Streams `SELECT <columns> FROM <table>` and hands every row to `f`, in
/// the order the files hold them (file path order, then row order: DuckDB
/// preserves insertion order). With `kept`, rows of other sessions are
/// skipped. Streaming matters: a materialized result keeps one mostly empty
/// chunk per file, and grindstone writes a file per session.
fn select(
    db: &Connection,
    t: &Table,
    cols: &[(&str, Want)],
    kept: Option<&HashSet<String>>,
    mut f: impl FnMut(&Row<'_>) -> Result<()>,
) -> Result<()> {
    if t.files.is_empty() {
        return Ok(());
    }
    let mut exprs: Vec<String> = cols.iter().map(|(c, w)| expr(t, c, *w)).collect();
    exprs.push(expr(t, "session_id", Want::Str));
    let key = cols.len();
    // Files of one shape go in chunks; mixed shapes need one query that
    // unions them by name.
    let chunks: Vec<&[PathBuf]> = if t.union {
        vec![&t.files[..]]
    } else {
        t.files.chunks(CHUNK).collect()
    };
    for files in chunks {
        let sql = format!(
            "SELECT {} FROM read_parquet({}, union_by_name = {}, hive_partitioning = false)",
            exprs.join(", "),
            list_sql(files),
            t.union
        );
        let mut stmt = db
            .prepare(&sql)
            .with_context(|| format!("{}: preparing the read", t.name))?;
        for batch in stmt.stream_arrow([])? {
            let cols: Vec<ArrayRef> = batch
                .columns()
                .iter()
                .map(|a| match a.data_type() {
                    DataType::Utf8 | DataType::Int64 | DataType::Boolean | DataType::Float64 => {
                        Ok(a.clone())
                    }
                    DataType::Null => Ok(new_null_array(&DataType::Utf8, a.len())),
                    _ => cast(a, &DataType::Utf8),
                })
                .collect::<std::result::Result<_, _>>()?;
            for i in 0..batch.num_rows() {
                let row = Row { cols: &cols, i };
                if let Some(kept) = kept {
                    let sid: Option<String> = row.get(key)?;
                    if !sid.is_some_and(|s| kept.contains(&s)) {
                        continue;
                    }
                }
                f(&row).with_context(|| format!("{}: decoding a row", t.name))?;
            }
        }
    }
    Ok(())
}

fn list(json: Option<String>) -> Vec<String> {
    json.and_then(|j| serde_json::from_str::<Vec<Option<String>>>(&j).ok())
        .map(|v| v.into_iter().flatten().collect())
        .unwrap_or_default()
}

/// Which sessions to keep: a time window on the session span and an optional
/// project match (substring, case-insensitive, against slug or cwd).
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub projects: Vec<String>,
}

impl Filter {
    fn keeps(&self, s: &Session) -> bool {
        if let Some(from) = self.from_ms {
            if s.end_ts < from {
                return false;
            }
        }
        if let Some(to) = self.to_ms {
            if s.start_ts >= to {
                return false;
            }
        }
        if self.projects.is_empty() {
            return true;
        }
        let slug = s.project.to_lowercase();
        let cwd = s.cwd.as_deref().unwrap_or("").to_lowercase();
        self.projects
            .iter()
            .any(|p| slug.contains(&p.to_lowercase()) || cwd.contains(&p.to_lowercase()))
    }
}

pub fn load_manifest(dir: &Path) -> Result<Manifest> {
    let p = dir.join("manifest.json");
    if !p.exists() {
        return Err(anyhow!(
            "{} has no manifest.json; point --out at a grindstone output directory",
            dir.display()
        ));
    }
    let data = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
    let m: Manifest = serde_json::from_slice(&data).context("parsing manifest.json")?;
    match m.schema_major() {
        Some(SUPPORTED_SCHEMA_MAJOR) => Ok(m),
        _ => Err(anyhow!(
            "manifest schema_version {:?} is not major {SUPPORTED_SCHEMA_MAJOR}",
            m.schema_version
        )),
    }
}

/// The manifests of several datasets as one: sources, table counts and
/// unknown types add up, coverage spans all of them; generator, config and
/// time zone come from the first.
pub fn merge_manifests(mut ms: Vec<Manifest>) -> Manifest {
    let mut out = ms.remove(0);
    for m in ms {
        if m.schema_version != out.schema_version {
            out.schema_version = format!("{}, {}", out.schema_version, m.schema_version);
        }
        out.generated_at = out.generated_at.max(m.generated_at);
        out.coverage.start = match (out.coverage.start, m.coverage.start) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        out.coverage.end = match (out.coverage.end, m.coverage.end) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        out.coverage.projects.extend(m.coverage.projects);
        out.sources.extend(m.sources);
        for (k, v) in m.tables {
            let t = out.tables.entry(k).or_default();
            t.rows += v.rows;
            t.files += v.files;
        }
        for (k, v) in m.unknown_types {
            *out.unknown_types.entry(k).or_default() += v;
        }
        out.incomplete_sessions.extend(m.incomplete_sessions);
    }
    out
}

/// Load the dataset under `dir`, keeping only sessions the filter accepts and
/// the child rows that belong to them.
pub fn load(dir: &Path, filter: &Filter) -> Result<Dataset> {
    load_all(&[dir.to_path_buf()], filter)
}

/// [`load`] over several datasets read as one.
pub fn load_all(dirs: &[PathBuf], filter: &Filter) -> Result<Dataset> {
    let manifests = dirs
        .iter()
        .map(|d| load_manifest(d))
        .collect::<Result<Vec<_>>>()?;
    let db = connect()?;
    let mut ds = Dataset {
        manifest: merge_manifests(manifests),
        ..Default::default()
    };
    let mut warnings = Vec::new();

    let t = open_table(&db, dirs, "sessions", &mut warnings)?;
    ds.columns
        .insert(t.name.clone(), t.columns.keys().cloned().collect());
    // sessions an older grindstone wrote have no file reads on record
    let predates_reads = t.oldest_stamp.is_some_and(|s| s < FILE_READS_SINCE);
    if t.files.is_empty() {
        bail!(
            "no sessions table under {}; run `grindstone scan` first",
            dirs.iter()
                .map(|d| d.join("facts").display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    use Want::*;
    let mut sessions = Vec::new();
    select(
        &db,
        &t,
        &[
            ("session_id", Str),
            ("project", Str),
            ("cwd", Str),
            ("git_branch", Str),
            ("entrypoint", Str),
            ("cli_version", Str),
            ("start_ts", Int),
            ("end_ts", Int),
            ("is_complete", Bool),
            ("models", List),
            ("n_cycles", Int),
            ("n_api_calls", Int),
            ("n_tool_calls", Int),
            ("n_tool_errors", Int),
            ("n_denials", Int),
            ("n_retries", Int),
            ("n_sidechains", Int),
            ("n_interrupted_cycles", Int),
            ("tokens_input", Int),
            ("tokens_output", Int),
            ("tokens_cache_read", Int),
            ("tokens_cache_write", Int),
            ("tokens_thinking", Int),
            ("files_touched", Int),
            ("wall_ms", Int),
            ("sum_agent_active_ms", Int),
            ("overlap_sessions", Int),
            ("agent", Str),
            ("parent_session_id", Str),
            ("declared_cost_usd", Float),
            ("declared_cost_has_unknown_model", Bool),
            ("declared_cost_final", Bool),
            ("declared_api_ms", Int),
            ("declared_tool_ms", Int),
            ("declared_duration_ms", Int),
        ],
        None,
        |r| {
            let int = |i: usize| -> Result<i64> { Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0)) };
            sessions.push(Session {
                session_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                project: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                cwd: r.get(2)?,
                git_branch: r.get(3)?,
                entrypoint: r.get(4)?,
                cli_version: r.get(5)?,
                start_ts: int(6)?,
                end_ts: int(7)?,
                is_complete: r.get::<_, Option<bool>>(8)?.unwrap_or(true),
                models: list(r.get(9)?),
                n_cycles: int(10)?,
                n_api_calls: int(11)?,
                n_tool_calls: int(12)?,
                n_tool_errors: int(13)?,
                n_denials: int(14)?,
                n_retries: int(15)?,
                n_sidechains: int(16)?,
                n_interrupted_cycles: int(17)?,
                tokens_input: int(18)?,
                tokens_output: int(19)?,
                tokens_cache_read: int(20)?,
                tokens_cache_write: int(21)?,
                tokens_thinking: int(22)?,
                files_touched: int(23)?,
                wall_ms: int(24)?,
                sum_agent_active_ms: int(25)?,
                overlap_sessions: int(26)?,
                agent: r
                    .get::<_, Option<String>>(27)?
                    .unwrap_or_else(|| "claude-code".into()),
                parent_session_id: r.get(28)?,
                declared_cost_usd: r.get(29)?,
                declared_cost_has_unknown_model: r.get(30)?,
                declared_cost_final: r.get(31)?,
                declared_api_ms: r.get(32)?,
                declared_tool_ms: r.get(33)?,
                declared_duration_ms: r.get(34)?,
            });
            Ok(())
        },
    )?;
    sessions.retain(|s| filter.keeps(s));
    sessions.sort_by(|a, b| {
        a.start_ts
            .cmp(&b.start_ts)
            .then(a.session_id.cmp(&b.session_id))
    });
    let kept: HashSet<String> = sessions.iter().map(|s| s.session_id.clone()).collect();
    let agent: HashMap<String, String> = sessions
        .iter()
        .map(|s| (s.session_id.clone(), s.agent.clone()))
        .collect();
    let unit = |sid: &str, path: Option<String>| -> Option<String> {
        unit_of(
            agent.get(sid).map_or("claude-code", String::as_str),
            sid,
            path.as_deref(),
        )
    };
    ds.sessions = sessions;

    let t = open_table(&db, dirs, "cycles", &mut warnings)?;
    ds.columns
        .insert(t.name.clone(), t.columns.keys().cloned().collect());
    select(
        &db,
        &t,
        &[
            ("cycle_id", Str),
            ("session_id", Str),
            ("prompt_ts", Int),
            ("prompt_kind", Str),
            ("prompt_chars", Int),
            ("first_response_ms", Int),
            ("agent_active_ms", Int),
            ("human_dwell_ms", Int),
            ("n_api_calls", Int),
            ("n_tool_calls", Int),
            ("n_tool_errors", Int),
            ("n_denials", Int),
            ("n_retries", Int),
            ("n_sidechains", Int),
            ("sidechain_tool_calls", Int),
            ("interrupted", Bool),
            ("tokens_input", Int),
            ("tokens_output", Int),
            ("tokens_cache_read", Int),
            ("tokens_cache_write", Int),
            ("tokens_thinking", Int),
            ("files_touched", Int),
            ("files_retouched", Int),
            ("ended_by", Str),
        ],
        Some(&kept),
        |r| {
            let int = |i: usize| -> Result<i64> { Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0)) };
            ds.cycles.push(Cycle {
                cycle_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                session_id: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                prompt_ts: int(2)?,
                prompt_kind: r
                    .get::<_, Option<String>>(3)?
                    .unwrap_or_else(|| "unknown".into()),
                prompt_chars: int(4)?,
                first_response_ms: r.get(5)?,
                agent_active_ms: int(6)?,
                human_dwell_ms: r.get(7)?,
                n_api_calls: int(8)?,
                n_tool_calls: int(9)?,
                n_tool_errors: int(10)?,
                n_denials: int(11)?,
                n_retries: int(12)?,
                n_sidechains: int(13)?,
                sidechain_tool_calls: int(14)?,
                interrupted: r.get::<_, Option<bool>>(15)?.unwrap_or(false),
                tokens_input: int(16)?,
                tokens_output: int(17)?,
                tokens_cache_read: int(18)?,
                tokens_cache_write: int(19)?,
                tokens_thinking: int(20)?,
                files_touched: int(21)?,
                files_retouched: int(22)?,
                ended_by: r
                    .get::<_, Option<String>>(23)?
                    .unwrap_or_else(|| "unknown".into()),
            });
            Ok(())
        },
    )?;

    let t = open_table(&db, dirs, "api_calls", &mut warnings)?;
    ds.columns
        .insert(t.name.clone(), t.columns.keys().cloned().collect());
    select(
        &db,
        &t,
        &[
            ("session_id", Str),
            ("ts", Int),
            ("model", Str),
            ("effort", Str),
            ("stop_reason", Str),
            ("input_tokens", Int),
            ("output_tokens", Int),
            ("cache_read_tokens", Int),
            ("cache_write_tokens", Int),
            ("cache_write_1h_tokens", Int),
            ("cache_write_5m_tokens", Int),
            ("thinking_tokens", Int),
            ("n_tool_uses", Int),
            ("source_path", Str),
        ],
        Some(&kept),
        |r| {
            let int = |i: usize| -> Result<i64> { Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0)) };
            let session_id = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            ds.api_calls.push(ApiCall {
                unit: unit(&session_id, r.get(13)?),
                session_id,
                ts: int(1)?,
                model: r
                    .get::<_, Option<String>>(2)?
                    .unwrap_or_else(|| "unknown".into()),
                effort: r.get(3)?,
                stop_reason: r
                    .get::<_, Option<String>>(4)?
                    .unwrap_or_else(|| "unknown".into()),
                input_tokens: int(5)?,
                output_tokens: int(6)?,
                cache_read_tokens: int(7)?,
                cache_write_tokens: int(8)?,
                cache_write_1h_tokens: int(9)?,
                cache_write_5m_tokens: int(10)?,
                thinking_tokens: int(11)?,
                n_tool_uses: int(12)?,
            });
            Ok(())
        },
    )?;

    let t = open_table(&db, dirs, "tool_calls", &mut warnings)?;
    ds.columns
        .insert(t.name.clone(), t.columns.keys().cloned().collect());
    select(
        &db,
        &t,
        &[
            ("session_id", Str),
            ("ts", Int),
            ("tool_name", Str),
            ("tool_category", Str),
            ("is_sidechain", Bool),
            ("duration_ms", Int),
            ("input_bytes", Int),
            ("result_bytes", Int),
            ("is_error", Bool),
            ("is_denied", Bool),
            ("is_interrupted", Bool),
            ("retry_of", Str),
            ("source_path", Str),
            ("exit_code", Int),
            ("input_sha256", Str),
            ("result_sha256", Str),
            ("result_source", Str),
            ("tool_call_id", Str),
        ],
        Some(&kept),
        |r| {
            let int = |i: usize| -> Result<i64> { Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0)) };
            let flag =
                |i: usize| -> Result<bool> { Ok(r.get::<_, Option<bool>>(i)?.unwrap_or(false)) };
            let session_id = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            ds.tool_calls.push(ToolCall {
                tool_call_id: r.get::<_, Option<String>>(17)?.unwrap_or_default(),
                unit: unit(&session_id, r.get(12)?),
                session_id,
                ts: int(1)?,
                tool_name: r
                    .get::<_, Option<String>>(2)?
                    .unwrap_or_else(|| "unknown".into()),
                tool_category: r
                    .get::<_, Option<String>>(3)?
                    .unwrap_or_else(|| "other".into()),
                command: None,
                is_sidechain: flag(4)?,
                duration_ms: r.get(5)?,
                input_bytes: int(6)?,
                result_bytes: int(7)?,
                is_error: flag(8)?,
                is_denied: flag(9)?,
                is_interrupted: flag(10)?,
                is_retry: r.get::<_, Option<String>>(11)?.is_some(),
                exit_code: r.get(13)?,
                input_sha256: r.get(14)?,
                result_sha256: r.get(15)?,
                result_source: r.get(16)?,
            });
            Ok(())
        },
    )?;

    let t = open_table(&db, dirs, "file_touches", &mut warnings)?;
    ds.columns
        .insert(t.name.clone(), t.columns.keys().cloned().collect());
    select(
        &db,
        &t,
        &[
            ("session_id", Str),
            ("ts", Int),
            ("path_sha256", Str),
            ("path", Str),
            ("ext", Str),
            ("op", Str),
            ("source_path", Str),
        ],
        Some(&kept),
        |r| {
            let session_id = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            ds.file_touches.push(FileTouch {
                unit: unit(&session_id, r.get(6)?),
                session_id,
                ts: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                path_sha256: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                path: r.get(3)?,
                ext: r.get(4)?,
                op: r
                    .get::<_, Option<String>>(5)?
                    .unwrap_or_else(|| "unknown".into()),
            });
            Ok(())
        },
    )?;

    let t = open_table(&db, dirs, "file_reads", &mut warnings)?;
    ds.columns
        .insert(t.name.clone(), t.columns.keys().cloned().collect());
    if predates_reads && t.files.is_empty() {
        ds.absent_tables.insert(t.name.clone());
    } else if predates_reads {
        warnings.push(format!(
            "file_reads: some sessions were written before schema {}.{} and have no file reads on \
             record; they count as sessions without reads (re-scan with `grindstone scan --force`)",
            FILE_READS_SINCE.0, FILE_READS_SINCE.1
        ));
    }
    select(
        &db,
        &t,
        &[
            ("session_id", Str),
            ("ts", Int),
            ("reader", Str),
            ("path_sha256", Str),
            ("path", Str),
            ("ext", Str),
            ("kind", Str),
            ("line_start", Int),
            ("line_end", Int),
            ("file_lines", Int),
            ("lines_from", Str),
            ("whole_file", Bool),
            ("source_path", Str),
        ],
        Some(&kept),
        |r| {
            let text = |i: usize| -> Result<String> {
                Ok(r.get::<_, Option<String>>(i)?
                    .unwrap_or_else(|| "unknown".into()))
            };
            let session_id = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            ds.file_reads.push(FileRead {
                unit: unit(&session_id, r.get(12)?),
                session_id,
                ts: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                reader: text(2)?,
                path_sha256: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                path: r.get(4)?,
                ext: r.get(5)?,
                kind: text(6)?,
                line_start: r.get(7)?,
                line_end: r.get(8)?,
                file_lines: r.get(9)?,
                lines_from: r.get(10)?,
                whole_file: r.get::<_, Option<bool>>(11)?.unwrap_or(false),
            });
            Ok(())
        },
    )?;

    let t = open_table(&db, dirs, "subagents", &mut warnings)?;
    ds.columns
        .insert(t.name.clone(), t.columns.keys().cloned().collect());
    select(
        &db,
        &t,
        &[
            ("session_id", Str),
            ("agent_id", Str),
            ("source_path", Str),
            ("agent_type", Str),
            ("workflow", Str),
            ("start_ts", Int),
            ("end_ts", Int),
        ],
        Some(&kept),
        |r| {
            let session_id = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            let agent_id = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            ds.subagents.push(Subagent {
                unit: unit_of(
                    "claude-code",
                    &session_id,
                    r.get::<_, Option<String>>(2)?.as_deref(),
                )
                .unwrap_or_else(|| format!("agent-{agent_id}")),
                session_id,
                agent_type: r.get(3)?,
                workflow: r.get(4)?,
                start_ts: r.get(5)?,
                end_ts: r.get(6)?,
            });
            Ok(())
        },
    )?;

    ds.cycles.sort_by(|a, b| {
        a.prompt_ts
            .cmp(&b.prompt_ts)
            .then(a.cycle_id.cmp(&b.cycle_id))
    });
    ds.api_calls.sort_by_key(|r| r.ts);
    ds.tool_calls.sort_by_key(|r| r.ts);
    ds.file_touches.sort_by_key(|r| r.ts);
    ds.file_reads.sort_by_key(|r| r.ts);
    ds.subagents
        .sort_by(|a, b| (a.start_ts, &a.unit).cmp(&(b.start_ts, &b.unit)));
    ds.warnings = warnings;
    Ok(ds)
}

/// Populate `ToolCall.command` from optional `tool_inputs/` content tables
/// (present when datasets were scanned with `grindstone scan --include-text`).
/// Returns `Ok(true)` when at least one `tool_inputs` file was loaded, or
/// `Ok(false)` when no `tool_inputs` table exists.
pub fn load_tool_commands(dirs: &[PathBuf], ds: &mut Dataset) -> Result<bool> {
    let db = connect()?;
    let t = open_table_in(&db, dirs, None, "tool_inputs", &mut ds.warnings)?;
    if t.files.is_empty() {
        return Ok(false);
    }
    let kept: HashSet<String> = ds.sessions.iter().map(|s| s.session_id.clone()).collect();
    if kept.is_empty() {
        return Ok(true);
    }
    use Want::*;
    let mut commands: HashMap<(String, String), String> = HashMap::new();
    select(
        &db,
        &t,
        &[
            ("session_id", Str),
            ("tool_call_id", Str),
            ("nested", Bool),
            ("command", Str),
        ],
        Some(&kept),
        |r| {
            let nested = r.get::<_, Option<bool>>(2)?.unwrap_or(false);
            if nested {
                return Ok(());
            }
            if let (Some(sid), Some(cid), Some(cmd)) = (
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(3)?,
            ) {
                if !cid.is_empty() && !cmd.is_empty() {
                    commands.entry((sid, cid)).or_insert(cmd);
                }
            }
            Ok(())
        },
    )?;
    for tc in &mut ds.tool_calls {
        if tc.command.is_none() && !tc.tool_call_id.is_empty() {
            if let Some(cmd) = commands.get(&(tc.session_id.clone(), tc.tool_call_id.clone())) {
                tc.command = Some(cmd.clone());
            }
        }
    }
    Ok(true)
}
