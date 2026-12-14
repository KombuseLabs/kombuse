//! File reads on grindstone's synthetic fixtures (`grindstone/tests/fixtures`):
//! the metrics over a session and over its transcripts, the report section
//! in every format, the same numbers from Parquet, and a dataset written
//! before grindstone's schema 1.8, which has no reads on record.

mod common;

use std::path::{Path, PathBuf};

use grindstone::layout::group;
use grindstone::{Agent, SessionOutput, TranscriptFile};
use grndreport::metrics::{self, Context, Index, Members, Scope};
use grndreport::model::Dataset;
use grndreport::{analyze, derived, Format, Options};

const CLAUDE: &str = "3f1c0a52-0000-4000-8000-00000000000a";
const CODEX: &str = "0199a6f0-0000-7000-8000-0000000000a1";
const READ_METRICS: [&str; 5] = [
    "file_reads",
    "files_read",
    "whole_file_reads",
    "lines_read",
    "lines_reread",
];

/// Every session of grindstone's Claude Code and Codex fixtures.
fn outputs(include_text: bool) -> Vec<SessionOutput> {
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
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../grindstone/tests/fixtures");
    let mut out = Vec::new();
    for (agent, dir) in [(Agent::ClaudeCode, "projects"), (Agent::Codex, "codex")] {
        let root = base.join(dir);
        let mut paths = Vec::new();
        walk(&root, &mut paths);
        paths.sort();
        let held: Vec<(String, Vec<u8>)> = paths
            .iter()
            .map(|p| {
                let rel = p.strip_prefix(&root).unwrap().to_string_lossy();
                (rel.replace('\\', "/"), std::fs::read(p).unwrap())
            })
            .collect();
        let files: Vec<TranscriptFile> = held
            .iter()
            .map(|(path, bytes)| TranscriptFile { path, bytes })
            .collect();
        let g = group(agent, files, |f| f.path);
        out.extend(g.sessions.iter().map(|s| s.derive(include_text)));
    }
    out
}

/// `(value, n, of)` of a metric over the members; None when the dataset
/// cannot know it.
fn value(ds: &Dataset, m: &Members, id: &str) -> Option<(Option<f64>, u64, u64)> {
    let cx = Context {
        pricing: None,
        columns: &ds.columns,
    };
    let v = metrics::compute(metrics::lookup(id).unwrap(), m, &cx)?;
    Some((v.value(), v.n, v.of))
}

fn read_values(ds: &Dataset, m: &Members) -> Vec<Option<(Option<f64>, u64, u64)>> {
    READ_METRICS.iter().map(|id| value(ds, m, id)).collect()
}

fn exact(v: f64, n: u64, of: u64) -> Option<(Option<f64>, u64, u64)> {
    Some((Some(v), n, of))
}

#[test]
fn metrics_count_reads_files_and_lines() {
    let ds = derived::dataset(&outputs(false));
    let idx = Index::new(&ds);

    // The Claude Code session: ten reads of six files. Eight returned text
    // (one was answered "unchanged", one is an image), two of them ask for
    // the whole file, six name their lines: 3 + 12 + 21 + 5 + 2 + 2. The
    // two lines `nl | sed` printed had been read before.
    let whole = idx.members([CLAUDE]);
    assert_eq!(
        read_values(&ds, &whole),
        [
            exact(10.0, 10, 10),
            exact(6.0, 10, 10),
            exact(2.0, 8, 8),
            exact(45.0, 6, 8),
            exact(2.0, 6, 8),
        ]
    );

    // Its own transcript and its subagent's are contexts of their own, and
    // their reads and lines add up to the session's.
    let own = idx.parts(&[(CLAUDE, Scope::Own)]);
    let sub = idx.parts(&[(CLAUDE, Scope::Subagent("agent-a1"))]);
    assert_eq!(value(&ds, &own, "file_reads"), exact(8.0, 8, 8));
    assert_eq!(value(&ds, &sub, "file_reads"), exact(2.0, 2, 2));
    assert_eq!(value(&ds, &own, "lines_read"), exact(43.0, 5, 6));
    assert_eq!(value(&ds, &sub, "lines_read"), exact(2.0, 1, 2));
    assert_eq!(value(&ds, &sub, "whole_file_reads"), exact(1.0, 2, 2));

    // The Codex thread: `sed -n '1,80p'` and `cat` in one command, then
    // `nl | sed -n '10,30p'` of the file sed had shown.
    let codex = idx.members([CODEX]);
    assert_eq!(
        read_values(&ds, &codex),
        [
            exact(3.0, 3, 3),
            exact(2.0, 3, 3),
            exact(1.0, 3, 3),
            exact(101.0, 2, 3),
            exact(21.0, 2, 3),
        ]
    );

    // Distinct files stay distinct over both: the two agents read one file
    // in common.
    let both = idx.members([CLAUDE, CODEX]);
    assert_eq!(value(&ds, &both, "files_read"), exact(7.0, 13, 13));
    assert_eq!(value(&ds, &both, "lines_reread"), exact(23.0, 8, 11));
}

#[test]
fn the_report_says_which_files_and_where() {
    let ds = derived::dataset(&outputs(true));
    let opts = Options {
        dataset_dir: "fixtures".into(),
        top: 3,
        pricing: None,
        filter_from: None,
        filter_to: None,
        filter_projects: vec![],
        sessions_in_dataset: ds.sessions.len(),
    };
    let r = analyze(&ds, &opts);
    let x = r.reads.as_ref().expect("file reads");
    assert_eq!((x.reads, x.files, x.text_reads), (13, 7, 11));
    assert_eq!(
        (x.lines_read, x.lines_reread, x.reads_with_lines),
        (146, 23, 8)
    );
    assert_eq!(
        (x.whole_file_reads, x.unchanged_reads, x.subagent_reads),
        (3, 1, 2)
    );
    assert!(x.has_paths);
    let readers: Vec<(&str, i64)> = x
        .readers
        .iter()
        .map(|r| (r.reader.as_str(), r.reads))
        .collect();
    assert_eq!(
        readers,
        [("Read", 5), ("cat", 3), ("nl", 2), ("sed", 2), ("tail", 1)]
    );

    // The most read file: four reads, two of them with lines, 40–51 of its
    // 51 and 10–30. The strip spans the file; nothing of its first lines
    // was read.
    assert_eq!(x.top_files.len(), 3);
    let f = &x.top_files[0];
    assert_eq!(f.file, "~/synthetic/src/retry.ts");
    assert_eq!(
        (f.reads, f.sessions, f.lines_read, f.lines_reread),
        (4, 1, 33, 0)
    );
    assert_eq!((f.extent, f.file_lines), (Some(51), Some(51)));
    assert_eq!(f.heat.len(), grndreport::reads::HEAT_SLICES);
    assert_eq!((f.heat[0], f.heat[10], f.heat[39]), (0, 1, 1));

    let md = Format::Markdown.render(&r);
    assert!(md.contains("## File reads"));
    assert!(md.contains("| `~/synthetic/src/retry.ts` |"));
    assert!(md.contains("13 reads of 7 files; 146 lines"));
    let text = Format::Text.render(&r);
    assert!(text.contains("\nFILE READS\n"));
    assert!(text.contains("by reader: Read 5, cat 3"));
    let html = Format::Html.render(&r);
    assert!(html.contains("<h2>File reads</h2>"));
    assert!(html.contains("~/synthetic/src/retry.ts, lines 40–41: 1 read<"));
    let json: serde_json::Value = serde_json::from_str(&Format::Json.render(&r)).unwrap();
    assert_eq!(json["reads"]["reads"], 13);
    assert_eq!(json["reads"]["top_files"][0]["extent"], 51);

    // Without paths a file is named by the hash of its path.
    let hashed = analyze(&derived::dataset(&outputs(false)), &opts);
    let x = hashed.reads.as_ref().unwrap();
    assert!(!x.has_paths);
    assert!(x.top_files[0].file.starts_with('#') && x.top_files[0].file.ends_with(".ts"));
    assert_eq!(x.top_files[0].lines_read, 33);
    assert!(Format::Markdown.render(&hashed).contains("named by a hash"));
}

/// The fixtures written as grindstone writes them and read back with DuckDB
/// give the same reads.
#[cfg(feature = "duckdb")]
#[test]
fn parquet_and_memory_agree() {
    use parquet::arrow::ArrowWriter;
    use parquet::file::metadata::KeyValue;
    use parquet::file::properties::WriterProperties;

    let outs = outputs(true);
    let tmp = tempfile::tempdir().unwrap();
    let version = grindstone::tables::SCHEMA_VERSION;
    std::fs::write(
        tmp.path().join("manifest.json"),
        format!(r#"{{"dataset": "grindstone", "schema_version": "{version}", "local_tz": "UTC"}}"#),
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
            let stamp = KeyValue::new("grindstone.schema_version".into(), version.to_string());
            let props = WriterProperties::builder()
                .set_key_value_metadata(Some(vec![stamp]))
                .build();
            let file = std::fs::File::create(&path).unwrap();
            let mut w = ArrowWriter::try_new(file, batch.schema(), Some(props)).unwrap();
            w.write(batch).unwrap();
            w.close().unwrap();
        }
    }
    let read = grndreport::load(tmp.path(), &grndreport::Filter::default()).unwrap();
    assert!(read.warnings.is_empty(), "{:?}", read.warnings);
    assert!(read.absent_tables.is_empty());
    let mem = derived::dataset(&outs);
    assert_eq!(read.file_reads.len(), mem.file_reads.len());
    let row = |r: &grndreport::model::FileRead| {
        format!(
            "{} {:?} {} {} {:?} {:?} {} {:?} {:?} {:?} {:?} {}",
            r.session_id,
            r.unit,
            r.reader,
            r.path_sha256,
            r.path,
            r.ext,
            r.kind,
            r.line_start,
            r.line_end,
            r.file_lines,
            r.lines_from,
            r.whole_file
        )
    };
    let rows = |ds: &Dataset| {
        let mut v: Vec<String> = ds.file_reads.iter().map(row).collect();
        v.sort();
        v
    };
    assert_eq!(rows(&read), rows(&mem));
    for id in [CLAUDE, CODEX] {
        let (a, b) = (Index::new(&read), Index::new(&mem));
        assert_eq!(
            read_values(&read, &a.members([id])),
            read_values(&mem, &b.members([id])),
            "{id}"
        );
    }
}

/// Files stamped with an older schema minor hold sessions whose reads were
/// never derived: the metrics are null, not zero, and the report says why
/// it has no section.
#[cfg(feature = "duckdb")]
#[test]
fn a_dataset_from_before_the_table_has_no_reads_on_record() {
    let tmp = tempfile::tempdir().unwrap();
    common::dataset(tmp.path(), Some("1.7.0"));
    let ds = grndreport::load(tmp.path(), &grndreport::Filter::default()).unwrap();
    assert!(ds.absent_tables.contains("file_reads"));
    let idx = Index::new(&ds);
    let ids: Vec<&str> = ds.sessions.iter().map(|s| s.session_id.as_str()).collect();
    let all = idx.members(ids);
    assert_eq!(read_values(&ds, &all), [None; 5]);
    // what the dataset does hold still counts
    assert!(value(&ds, &all, "tool_calls").is_some());

    let opts = Options {
        dataset_dir: tmp.path().display().to_string(),
        top: 12,
        pricing: None,
        filter_from: None,
        filter_to: None,
        filter_projects: vec![],
        sessions_in_dataset: ds.sessions.len(),
    };
    let r = analyze(&ds, &opts);
    assert!(r.reads.is_none());
    assert!(r.notes.iter().any(|n| n.starts_with("no file reads")));
    assert!(!Format::Markdown.render(&r).contains("## File reads"));

    // the same files stamped with the current version have none: zero
    let tmp = tempfile::tempdir().unwrap();
    common::dataset(tmp.path(), Some(grindstone::tables::SCHEMA_VERSION));
    let ds = grndreport::load(tmp.path(), &grndreport::Filter::default()).unwrap();
    assert!(ds.absent_tables.is_empty());
    let idx = Index::new(&ds);
    let ids: Vec<&str> = ds.sessions.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(
        value(&ds, &idx.members(ids), "file_reads"),
        exact(0.0, 0, 0)
    );
    let r = analyze(&ds, &opts);
    assert_eq!(r.reads.as_ref().map(|x| x.reads), Some(0));
    assert!(!Format::Markdown.render(&r).contains("## File reads"));
}
