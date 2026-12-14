//! Opt-in comparison of this build against a baseline grindstone binary over
//! a real transcript corpus. The corpus never enters the repository.
//!
//! Freeze a copy first, so both runs read identical bytes and mtimes:
//!
//! ```sh
//! rsync -a --prune-empty-dirs --include='*/' --include='*.jsonl' --include='*.meta.json' \
//!     --exclude='*' \
//!     ~/.claude/projects/ /private/place/corpus/
//! GRINDSTONE_CORPUS=/private/place/corpus \
//! GRINDSTONE_BASELINE_BIN=/path/to/grindstone-from-baseline-commit \
//!     cargo test --release --test corpus -- --ignored --nocapture
//! ```
//!
//! For a Codex home, freeze `sessions/` and `archived_sessions/` the same way
//! (`*.jsonl` and `*.jsonl.zst`) and add `GRINDSTONE_AGENT=codex`.
//!
//! Both builds scan with `--include-text`, so the content tables and raw file
//! paths are compared too. Every Parquet file must match value for value and
//! schema for schema; the manifests must match except for run-specific fields.
//!
//! When a change is meant to alter the content tables only (new texts, new
//! tool inputs), add `GRINDSTONE_CORPUS_COMPARE=facts`: then only the files
//! below `facts/` must match, and the manifests except for `schema_version`
//! and the content tables' counts.

mod common;

use std::path::Path;
use std::process::Command;

use grindstone::tables::CONTENT_TABLES;

fn scan_with(bin: &Path, corpus: &Path, out: &Path) {
    let agent = std::env::var("GRINDSTONE_AGENT").unwrap_or_else(|_| "claude-code".into());
    let status = Command::new(bin)
        .args([
            "scan",
            "--agent",
            &agent,
            "--include-text",
            "--force",
            "--root",
        ])
        .arg(corpus)
        .arg("--out")
        .arg(out)
        .status()
        .unwrap_or_else(|e| panic!("running {}: {e}", bin.display()));
    assert!(status.success(), "{} scan failed: {status}", bin.display());
}

#[test]
#[ignore = "needs GRINDSTONE_CORPUS and GRINDSTONE_BASELINE_BIN"]
fn corpus_matches_baseline() {
    let corpus = std::env::var_os("GRINDSTONE_CORPUS").expect("GRINDSTONE_CORPUS");
    let baseline = std::env::var_os("GRINDSTONE_BASELINE_BIN").expect("GRINDSTONE_BASELINE_BIN");
    let (corpus, baseline) = (Path::new(&corpus), Path::new(&baseline));
    let base_out = common::scratch_dir("corpus-baseline");
    let cand_out = common::scratch_dir("corpus-candidate");

    scan_with(baseline, corpus, &base_out);
    scan_with(
        Path::new(env!("CARGO_BIN_EXE_grindstone")),
        corpus,
        &cand_out,
    );

    let facts_only = std::env::var("GRINDSTONE_CORPUS_COMPARE").is_ok_and(|v| v == "facts");
    let manifest = |out: &Path| {
        let snapshot = common::manifest_snapshot(out);
        if !facts_only {
            return snapshot;
        }
        let mut v: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("schema_version");
        if let Some(tables) = obj.get_mut("tables").and_then(|t| t.as_object_mut()) {
            tables.retain(|name, _| !CONTENT_TABLES.contains(&name.as_str()));
        }
        serde_json::to_string_pretty(&v).unwrap()
    };
    assert_eq!(manifest(&base_out), manifest(&cand_out), "manifests differ");
    let files_of = |out: &Path| {
        let mut files = common::parquet_files(out);
        files.retain(|f| !facts_only || f.starts_with("facts/"));
        files
    };
    let files = files_of(&base_out);
    assert_eq!(files, files_of(&cand_out), "different file sets");
    let mut mismatched = Vec::new();
    for rel in &files {
        if common::dump_file(&base_out.join(rel)) != common::dump_file(&cand_out.join(rel)) {
            mismatched.push(rel.clone());
        }
    }
    println!(
        "compared {} parquet files: {} identical, {} different",
        files.len(),
        files.len() - mismatched.len(),
        mismatched.len()
    );
    assert!(
        mismatched.is_empty(),
        "files differ (first 20): {:#?}",
        &mismatched[..mismatched.len().min(20)]
    );
}
