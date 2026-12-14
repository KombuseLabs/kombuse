//! Checks a dataset's Parquet files against grindstone's table contract
//! (`grindstone::tables::Table::schema`): column names, types and
//! nullability, once per distinct file shape.
//!
//! A file written by an older grindstone minor (its
//! `grindstone.schema_version` stamp) lacks the columns added since: they are
//! named as `absent`, a note. A file of a newer minor than the contract has
//! columns this build does not know: `newer`, a note too. Files without a
//! stamp, or of the contract's own version, are held to it strictly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use duckdb::Connection;
use grindstone::arrow::datatypes::DataType;
use grindstone::tables::{Table, SCHEMA_VERSION};
use serde::Serialize;

use crate::read::{connect, lit, load_manifest, walk_parquet, KV_SCHEMA_VERSION};

/// Files per metadata query; see `read::CHUNK`.
const CHUNK: usize = 128;

#[derive(Debug, Clone, Serialize)]
pub struct SchemaReport {
    /// The contract this build of grndreport checks against.
    pub contract_version: String,
    pub datasets: Vec<DatasetVersion>,
    pub tables: Vec<TableCheck>,
    /// No table has an error-level issue.
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DatasetVersion {
    pub dir: String,
    pub schema_version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableCheck {
    pub table: String,
    pub files: usize,
    /// One entry per distinct column layout found among the files.
    pub shapes: Vec<ShapeCheck>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShapeCheck {
    pub files: usize,
    pub example: String,
    /// The example file's `grindstone.schema_version` stamp.
    pub schema_version: Option<String>,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Issue {
    pub column: String,
    /// `missing`, `unexpected`, `type`, `nullable` (the file allows nulls the
    /// contract excludes) are errors; `required` (the file is stricter than
    /// the contract), `absent` (missing from a file of an older minor) and
    /// `newer` (unexpected in a file of a newer minor) are notes.
    pub kind: String,
    pub expected: Option<String>,
    pub found: Option<String>,
}

impl Issue {
    pub fn is_error(&self) -> bool {
        !matches!(self.kind.as_str(), "required" | "absent" | "newer")
    }
}

/// The DuckDB type a column of this arrow type reads as.
pub fn duck_type(dt: &DataType) -> String {
    match dt {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR".into(),
        DataType::Dictionary(_, v) => duck_type(v),
        DataType::Int8 => "TINYINT".into(),
        DataType::Int16 => "SMALLINT".into(),
        DataType::Int32 => "INTEGER".into(),
        DataType::Int64 => "BIGINT".into(),
        DataType::UInt32 => "UINTEGER".into(),
        DataType::UInt64 => "UBIGINT".into(),
        DataType::Boolean => "BOOLEAN".into(),
        DataType::Float32 => "FLOAT".into(),
        DataType::Float64 => "DOUBLE".into(),
        DataType::Timestamp(_, Some(_)) => "TIMESTAMP WITH TIME ZONE".into(),
        DataType::Timestamp(_, None) => "TIMESTAMP".into(),
        DataType::List(f) | DataType::LargeList(f) => format!("{}[]", duck_type(f.data_type())),
        other => format!("{other:?}"),
    }
}

fn table_dir(dir: &Path, t: Table) -> PathBuf {
    match t {
        Table::Texts => dir.join("texts"),
        _ => dir.join("facts").join(t.name()),
    }
}

/// One top-level column as a file declares it: DuckDB type and whether the
/// Parquet field is `REQUIRED`.
type Columns = BTreeMap<String, (String, bool)>;

/// The top-level columns of one file.
fn columns_of(db: &Connection, file: &Path) -> Result<Columns> {
    let f = lit(&file.display().to_string());
    let mut out = Columns::new();
    let mut stmt = db.prepare(&format!(
        "SELECT column_name, column_type FROM (DESCRIBE SELECT * FROM \
         read_parquet([{f}], hive_partitioning = false))"
    ))?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (name, ty) = row?;
        out.insert(name, (ty, false));
    }
    // parquet_schema lists the root, then each column (a list column as a
    // group followed by its nested fields, which never share a top-level
    // name); the first row of a name is the top-level field.
    let mut stmt = db.prepare(&format!(
        "SELECT name, repetition_type FROM parquet_schema([{f}])"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let (name, rep) = row?;
        if seen.insert(name.clone()) {
            if let Some(c) = out.get_mut(&name) {
                c.1 = rep.as_deref() == Some("REQUIRED");
            }
        }
    }
    Ok(out)
}

/// The file's `grindstone.schema_version` stamp, if it carries one.
fn stamp_of(db: &Connection, file: &Path) -> Result<Option<String>> {
    let mut stmt = db.prepare(&format!(
        "SELECT decode(value) FROM parquet_kv_metadata([{}]) WHERE decode(key) = {}",
        lit(&file.display().to_string()),
        lit(KV_SCHEMA_VERSION)
    ))?;
    let mut rows = stmt.query([])?;
    Ok(match rows.next()? {
        Some(r) => r.get(0)?,
        None => None,
    })
}

/// How a file's stamp relates to the contract: the same major and an older
/// (`Less`) or newer (`Greater`) minor; None for another major, no stamp or
/// an unreadable one.
fn minor_order(stamp: Option<&str>) -> Option<std::cmp::Ordering> {
    let parse = |v: &str| -> Option<(u64, u64)> {
        let mut it = v.split('.').map(|x| x.parse::<u64>().ok());
        Some((it.next()??, it.next()??))
    };
    let (fm, fmin) = parse(stamp?)?;
    let (cm, cmin) = parse(SCHEMA_VERSION)?;
    (fm == cm).then(|| fmin.cmp(&cmin))
}

/// Shape key of every file: its leaf columns with types and repetition, and
/// its schema version stamp.
fn shapes(db: &Connection, files: &[PathBuf]) -> Result<BTreeMap<String, Vec<PathBuf>>> {
    let mut out: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for chunk in files.chunks(CHUNK) {
        let list: Vec<String> = chunk
            .iter()
            .map(|p| lit(&p.display().to_string()))
            .collect();
        // The schema version stamp is part of the key: files of one layout
        // but different minors are judged differently.
        let list = list.join(",");
        let mut stmt = db.prepare(&format!(
            "SELECT s.file_name, s.shape || '|' || coalesce(k.v, '') FROM ( \
               SELECT file_name, CAST(list_sort(list(name || ':' || coalesce(type, '') || ':' || \
                      coalesce(CAST(logical_type AS VARCHAR), '') || ':' || \
                      coalesce(repetition_type, ''))) AS VARCHAR) AS shape \
               FROM parquet_schema([{list}]) GROUP BY file_name) s \
             LEFT JOIN ( \
               SELECT file_name, decode(value) AS v FROM parquet_kv_metadata([{list}]) \
               WHERE decode(key) = {key}) k ON k.file_name = s.file_name",
            key = lit(KV_SCHEMA_VERSION)
        ))?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let by_name: BTreeMap<String, String> = rows.collect::<duckdb::Result<_>>()?;
        for p in chunk {
            if let Some(shape) = by_name.get(&p.display().to_string()) {
                out.entry(shape.clone()).or_default().push(p.clone());
            }
        }
    }
    Ok(out)
}

fn compare(t: Table, found: &Columns, stamp: Option<&str>) -> Vec<Issue> {
    let order = minor_order(stamp);
    let older = order == Some(std::cmp::Ordering::Less);
    let newer = order == Some(std::cmp::Ordering::Greater);
    let schema = t.schema();
    let mut issues = Vec::new();
    for field in schema.fields() {
        let want = duck_type(field.data_type());
        match found.get(field.name()) {
            None => issues.push(Issue {
                column: field.name().clone(),
                kind: if older { "absent" } else { "missing" }.into(),
                expected: Some(want),
                found: None,
            }),
            Some((ty, required)) => {
                if *ty != want {
                    issues.push(Issue {
                        column: field.name().clone(),
                        kind: "type".into(),
                        expected: Some(want),
                        found: Some(ty.clone()),
                    });
                }
                // A list's outer nullability is part of the contract like a
                // scalar's; its elements' is not checked here.
                if !field.is_nullable() && !required {
                    issues.push(Issue {
                        column: field.name().clone(),
                        kind: "nullable".into(),
                        expected: Some("REQUIRED".into()),
                        found: Some("OPTIONAL".into()),
                    });
                }
                if field.is_nullable() && *required {
                    issues.push(Issue {
                        column: field.name().clone(),
                        kind: "required".into(),
                        expected: Some("OPTIONAL".into()),
                        found: Some("REQUIRED".into()),
                    });
                }
            }
        }
    }
    for (name, (ty, _)) in found {
        if schema.field_with_name(name).is_err() {
            issues.push(Issue {
                column: name.clone(),
                kind: if newer { "newer" } else { "unexpected" }.into(),
                expected: None,
                found: Some(ty.clone()),
            });
        }
    }
    issues
}

/// Checks every table of the datasets under `dirs` against the contract.
pub fn check(dirs: &[PathBuf]) -> Result<SchemaReport> {
    let mut datasets = Vec::new();
    for d in dirs {
        let m = load_manifest(d)?;
        datasets.push(DatasetVersion {
            dir: d.display().to_string(),
            schema_version: m.schema_version,
        });
    }
    let db = connect()?;
    let mut tables = Vec::new();
    for t in Table::ALL {
        let files: Vec<PathBuf> = dirs
            .iter()
            .flat_map(|d| walk_parquet(&table_dir(d, t)))
            .collect();
        let mut check = TableCheck {
            table: t.name().to_string(),
            files: files.len(),
            shapes: Vec::new(),
        };
        for (_, group) in shapes(&db, &files)? {
            let found = columns_of(&db, &group[0])?;
            let stamp = stamp_of(&db, &group[0])?;
            check.shapes.push(ShapeCheck {
                files: group.len(),
                example: group[0].display().to_string(),
                issues: compare(t, &found, stamp.as_deref()),
                schema_version: stamp,
            });
        }
        check.shapes.sort_by_key(|s| std::cmp::Reverse(s.files));
        tables.push(check);
    }
    let ok = tables.iter().all(|t| {
        t.shapes
            .iter()
            .all(|s| s.issues.iter().all(|i| !i.is_error()))
    });
    Ok(SchemaReport {
        contract_version: SCHEMA_VERSION.to_string(),
        datasets,
        tables,
        ok,
    })
}

/// A plain-text rendering for a terminal or an agent.
pub fn render_text(r: &SchemaReport) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "grindstone schema contract {} ({})\n",
        r.contract_version,
        if r.ok { "conforms" } else { "does not conform" }
    ));
    for d in &r.datasets {
        s.push_str(&format!(
            "dataset {} (schema_version {})\n",
            d.dir, d.schema_version
        ));
    }
    for t in &r.tables {
        if t.files == 0 {
            s.push_str(&format!("\n{:<14} no files\n", t.table));
            continue;
        }
        let errors: usize = t
            .shapes
            .iter()
            .map(|sh| sh.issues.iter().filter(|i| i.is_error()).count())
            .sum();
        s.push_str(&format!(
            "\n{:<14} {} files, {} shape{}, {}\n",
            t.table,
            t.files,
            t.shapes.len(),
            if t.shapes.len() == 1 { "" } else { "s" },
            if errors == 0 {
                "ok".to_string()
            } else {
                format!("{errors} issue(s)")
            }
        ));
        for sh in &t.shapes {
            if sh.issues.is_empty() {
                continue;
            }
            s.push_str(&format!(
                "  {} file(s) like {} (schema_version {})\n",
                sh.files,
                sh.example,
                sh.schema_version.as_deref().unwrap_or("none")
            ));
            for i in &sh.issues {
                s.push_str(&format!(
                    "    {:<10} {:<34} expected {:<26} found {}\n",
                    i.kind,
                    i.column,
                    i.expected.as_deref().unwrap_or("-"),
                    i.found.as_deref().unwrap_or("-")
                ));
            }
        }
    }
    s
}
