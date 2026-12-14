//! Canonical text dumps of a grindstone dataset, for snapshots and for
//! comparing two builds. Types are spelled out explicitly (not via arrow's
//! Debug/Display, which change between arrow releases) and every value goes
//! through arrow's display formatter. Row order is kept: it is output too.

#![allow(dead_code)]

use std::fs;
use std::path::PathBuf;

pub fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn fixture_root() -> PathBuf {
    manifest_dir().join("tests/fixtures/projects")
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

/// Every file read of a session as `<call> <reader> <path> <kind> <lines>`:
/// the lines as `<start>-<end>` (`$` for the end of the file), then the
/// file's length where the result states it and where the lines are known
/// from; `?` where the transcript does not say which lines. A call that
/// asks for the whole file says `whole`; reads of a subagent end in
/// `sidechain`.
pub fn file_reads(out: &grindstone::SessionOutput) -> Vec<String> {
    out.file_reads
        .iter()
        .map(|r| {
            let mut s = format!(
                "{} {} {} {}",
                r.tool_call_id,
                r.reader,
                r.path.as_deref().unwrap_or(&r.path_sha256),
                r.kind
            );
            match (r.line_start, r.line_end) {
                (Some(a), Some(b)) => s.push_str(&format!(" {a}-{b}")),
                (Some(a), None) => s.push_str(&format!(" {a}-$")),
                _ => s.push_str(" ?"),
            }
            if let Some(n) = r.file_lines {
                s.push_str(&format!(" of {n}"));
            }
            if let Some(from) = r.lines_from {
                s.push_str(&format!(" ({from})"));
            }
            if r.whole_file {
                s.push_str(" whole");
            }
            if r.is_sidechain {
                s.push_str(" sidechain");
            }
            s
        })
        .collect()
}

/// Compare `actual` with `tests/snapshots/<name>`. `UPDATE_SNAPSHOTS=1`
/// rewrites the snapshot; on a mismatch the actual text is left in cargo's
/// scratch space for diffing.
pub fn assert_snapshot(name: &str, actual: &str) {
    let path = manifest_dir().join("tests/snapshots").join(name);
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
