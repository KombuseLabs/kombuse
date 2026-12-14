//! Paths into the library's fixtures, snapshots of this crate, and canonical
//! text dumps of a grindstone dataset. Types are spelled out explicitly (not
//! via arrow's Debug/Display, which change between arrow releases) and every
//! value goes through arrow's display formatter. Row order is kept: it is
//! output too.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use arrow::array::ArrayRef;
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field};
use arrow::util::display::{ArrayFormatter, FormatOptions};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

/// The library's directory: the synthetic fixtures live there
/// (`tests/fixtures`, written by `tools/synthetic_fixtures.py`).
pub fn library_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

pub fn fixture_root() -> PathBuf {
    library_dir().join("tests/fixtures/projects")
}

pub fn codex_root() -> PathBuf {
    library_dir().join("tests/fixtures/codex")
}

pub fn antigravity_root() -> PathBuf {
    library_dir().join("tests/fixtures/antigravity")
}

/// A fresh, empty directory below cargo's per-test scratch space.
pub fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Compare `actual` with `tests/snapshots/<name>` of this crate.
/// `UPDATE_SNAPSHOTS=1` rewrites the snapshot; on a mismatch the actual text
/// is left in cargo's scratch space for diffing.
pub fn assert_snapshot(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(name);
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing snapshot {}; run with UPDATE_SNAPSHOTS=1",
            path.display()
        )
    });
    if expected != actual {
        let got = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.actual"));
        fs::write(&got, actual).unwrap();
        panic!(
            "snapshot {name} differs: diff {} {}",
            path.display(),
            got.display()
        );
    }
}

fn type_name(dt: &DataType) -> String {
    match dt {
        DataType::Dictionary(k, v) => format!("dict<{},{}>", type_name(k), type_name(v)),
        DataType::List(f) => format!("list<{}>", field_name(f)),
        DataType::Timestamp(unit, tz) => {
            format!("timestamp<{unit:?},{}>", tz.as_deref().unwrap_or("-"))
        }
        DataType::Utf8 => "utf8".into(),
        DataType::Int32 => "int32".into(),
        DataType::Int64 => "int64".into(),
        DataType::Boolean => "bool".into(),
        DataType::Float64 => "float64".into(),
        other => panic!("type {other:?} has no canonical name yet; add it here"),
    }
}

fn field_name(f: &Field) -> String {
    let null = if f.is_nullable() { "?" } else { "" };
    format!("{}:{}{null}", f.name(), type_name(f.data_type()))
}

/// One Parquet file: its schema line, then one line per row in file order.
pub fn dump_file(path: &Path) -> String {
    let file = File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).unwrap();
    let schema = builder.schema().clone();
    let mut out: Vec<String> = vec![schema
        .fields()
        .iter()
        .map(|f| field_name(f))
        .collect::<Vec<_>>()
        .join(", ")];
    let opts = FormatOptions::default().with_null("∅");
    for batch in builder.build().unwrap() {
        let batch = batch.unwrap();
        // Named timezones need arrow's chrono-tz feature to display; the
        // zone is part of the schema line, so values print as wall-clock UTC.
        let columns: Vec<ArrayRef> = batch
            .columns()
            .iter()
            .map(|c| match c.data_type() {
                DataType::Timestamp(unit, Some(_)) => {
                    cast(c, &DataType::Timestamp(*unit, None)).unwrap()
                }
                _ => c.clone(),
            })
            .collect();
        let formatters: Vec<_> = columns
            .iter()
            .map(|c| ArrayFormatter::try_new(c.as_ref(), &opts).unwrap())
            .collect();
        for row in 0..batch.num_rows() {
            let cells: Vec<String> = formatters
                .iter()
                .zip(schema.fields())
                .map(|(f, field)| {
                    let value = f.value(row).to_string();
                    format!("{}={}", field.name(), value.escape_debug())
                })
                .collect();
            out.push(cells.join(" | "));
        }
    }
    out.join("\n")
}

/// Every `.parquet` file below `dir`, as paths relative to `dir`, sorted.
pub fn parquet_files(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(base, &p, out);
            } else if p.extension().is_some_and(|x| x == "parquet") {
                out.push(p.strip_prefix(base).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Relative path → canonical dump for every file of a dataset. With
/// `strip_date` the local-timezone `date=` partition segment is dropped from
/// the keys, so snapshots do not depend on the machine's timezone.
pub fn dump_dataset(out: &Path, strip_date: bool) -> BTreeMap<String, String> {
    parquet_files(out)
        .into_iter()
        .map(|rel| {
            let dump = dump_file(&out.join(&rel));
            let key = if strip_date {
                rel.split('/')
                    .filter(|seg| !seg.starts_with("date="))
                    .collect::<Vec<_>>()
                    .join("/")
            } else {
                rel
            };
            (key, dump)
        })
        .collect()
}

/// `manifest.json` without the fields that change on every run or machine.
pub fn manifest_snapshot(out: &Path) -> String {
    let raw = fs::read_to_string(out.join("manifest.json")).unwrap();
    let mut v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let obj = v.as_object_mut().unwrap();
    for volatile in ["generated_at", "local_tz", "generator"] {
        obj.remove(volatile);
    }
    serde_json::to_string_pretty(&v).unwrap()
}
