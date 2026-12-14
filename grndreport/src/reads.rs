//! What file reads add up to: the lines an agent was shown, the lines it
//! was shown again, and where in each file they fall (grindstone's
//! `file_reads`, schema 1.8).
//!
//! A text read with a first and a last line counts its lines. Lines count
//! as shown *again* when an earlier read of the same file had already shown
//! them to the same transcript: the session's own or one subagent's, since
//! each is a context of its own. A read to the end of a file of unknown
//! length (`cat f`) counts no lines itself, but what follows it in the same
//! file is shown again.
//!
//! What this cannot see, so the numbers lean high: an edit between two
//! reads (reading one's own change back is no waste), a compaction (after
//! which the earlier lines are gone from the context), and a command that
//! asks for more lines than the file has (`sed -n '1,400p'` of 50 lines
//! counts 400: a command's lines are the ones it asks for). Line numbers
//! are those at the time of each read; across sessions they compare only as
//! far as the file stayed the same.

use std::collections::{BTreeSet, HashMap};

use serde::Serialize;

use crate::model::FileRead;
use crate::util::{ratio, tilde};

/// Line ranges already shown: disjoint and sorted.
#[derive(Debug, Default)]
struct Shown(Vec<(i64, i64)>);

impl Shown {
    /// How many of the lines `a..=b` are among them.
    fn overlap(&self, a: i64, b: i64) -> i64 {
        self.0
            .iter()
            .map(|&(s, e)| (e.min(b) - s.max(a) + 1).max(0))
            .sum()
    }

    fn add(&mut self, a: i64, b: i64) {
        let (mut a, mut b) = (a, b);
        let mut rest = Vec::with_capacity(self.0.len() + 1);
        for &(s, e) in &self.0 {
            // touching ranges merge too
            if e.saturating_add(1) < a || s > b.saturating_add(1) {
                rest.push((s, e));
            } else {
                (a, b) = (a.min(s), b.max(e));
            }
        }
        rest.push((a, b));
        rest.sort_unstable();
        self.0 = rest;
    }
}

/// The lines of one text read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadLines {
    /// Its lines, None when the transcript does not say a first and a last.
    pub lines: Option<i64>,
    /// Of those, the lines an earlier read had shown the same transcript.
    pub again: Option<i64>,
}

/// Per text read of `reads`, in their order, its lines and how many of them
/// had been shown before; reads of another kind (`unchanged`, `image`) are
/// left out.
pub fn read_lines<'a>(reads: impl IntoIterator<Item = &'a FileRead>) -> Vec<ReadLines> {
    let text: Vec<&FileRead> = reads.into_iter().filter(|r| r.kind == "text").collect();
    // the reads of one file by one transcript, in time order
    type Key<'k> = (&'k str, Option<&'k str>, &'k str);
    let mut by: HashMap<Key, Vec<usize>> = HashMap::new();
    for (i, r) in text.iter().enumerate() {
        let key = (
            r.session_id.as_str(),
            r.unit.as_deref(),
            r.path_sha256.as_str(),
        );
        by.entry(key).or_default().push(i);
    }
    let mut out = vec![ReadLines::default(); text.len()];
    for idx in by.values_mut() {
        idx.sort_by_key(|&i| (text[i].ts, i));
        let mut shown = Shown::default();
        for &i in idx.iter() {
            match (text[i].line_start, text[i].line_end) {
                (Some(a), Some(b)) if b >= a => {
                    out[i] = ReadLines {
                        lines: Some(b - a + 1),
                        again: Some(shown.overlap(a, b)),
                    };
                    shown.add(a, b);
                }
                (Some(a), None) => shown.add(a, i64::MAX),
                _ => {}
            }
        }
    }
    out
}

/// How many slices a file's heat strip has.
pub const HEAT_SLICES: usize = 40;

/// The file reads of a report.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Reads {
    /// Rows: one per file and line range a call showed.
    pub reads: i64,
    /// Distinct files, by path.
    pub files: i64,
    /// Reads that returned text.
    pub text_reads: i64,
    /// Text reads that ask for the whole file.
    pub whole_file_reads: i64,
    /// Reads Claude Code answered with "unchanged": asked again, nothing
    /// returned.
    pub unchanged_reads: i64,
    /// Reads by subagents.
    pub subagent_reads: i64,
    /// Text reads with a first and a last line: what the line counts cover.
    pub reads_with_lines: i64,
    pub lines_read: i64,
    /// Of `lines_read`, the lines the same transcript had been shown before.
    pub lines_reread: i64,
    pub reread_share: f64,
    /// Whether files are named by their path (a dataset scanned with
    /// `--include-text`) or by a hash.
    pub has_paths: bool,
    pub readers: Vec<ReaderRow>,
    /// The files read most often.
    pub top_files: Vec<FileRow>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ReaderRow {
    /// `Read` or the command: `cat`, `sed`, `head`, `tail`, `nl`.
    pub reader: String,
    pub reads: i64,
    pub files: i64,
    pub lines_read: i64,
    pub share: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct FileRow {
    /// The path, or `#<hash>.<ext>` in a dataset without paths.
    pub file: String,
    pub reads: i64,
    pub sessions: i64,
    pub lines_read: i64,
    pub lines_reread: i64,
    /// The file's length where a result states it (the largest stated).
    pub file_lines: Option<i64>,
    /// The lines the heat strip spans: the file's length, else the highest
    /// line a result returned, else the highest line a call asks for (which
    /// the file may not have). None when no read names a line: a file only
    /// ever read whole, by a command (`cat f`), has a length the transcript
    /// does not say.
    pub extent: Option<i64>,
    /// Reads per slice of the extent ([`HEAT_SLICES`] of them): how many
    /// text reads showed at least one line of the slice. Empty without an
    /// extent.
    pub heat: Vec<i64>,
}

fn label(r: &FileRead) -> String {
    match &r.path {
        Some(p) => tilde(p),
        None => {
            let hash = &r.path_sha256[..r.path_sha256.len().min(10)];
            match &r.ext {
                Some(ext) => format!("#{hash}.{ext}"),
                None => format!("#{hash}"),
            }
        }
    }
}

/// The slices of a strip over `extent` lines that the lines `a..=b` touch.
fn slices(a: i64, b: i64, extent: i64) -> std::ops::RangeInclusive<usize> {
    let n = HEAT_SLICES as i64;
    let (a, b) = (a.clamp(1, extent), b.clamp(1, extent));
    let first = (a - 1) * n / extent;
    let last = ((b * n + extent - 1) / extent - 1).clamp(first, n - 1);
    first as usize..=last as usize
}

fn file_row(rows: &[&FileRead], lines: &[ReadLines]) -> FileRow {
    let sessions: BTreeSet<&str> = rows.iter().map(|r| r.session_id.as_str()).collect();
    let text = || rows.iter().filter(|r| r.kind == "text");
    let file_lines = text().filter_map(|r| r.file_lines).max();
    // what came back says how long the file is at least; what a call asks
    // for only where nothing else does (a read from line 1 on names no
    // line of its own)
    let returned = text()
        .filter(|r| r.lines_from.as_deref() != Some("input"))
        .filter_map(|r| r.line_end)
        .max();
    let asked = text()
        .flat_map(|r| [r.line_end, r.line_start.filter(|a| *a > 1)])
        .flatten()
        .max();
    let extent = file_lines.max(returned).or(asked).filter(|n| *n >= 1);
    let mut heat = Vec::new();
    if let Some(extent) = extent {
        heat = vec![0; HEAT_SLICES];
        for r in text() {
            // lines asked for beyond the file's end showed nothing
            if let Some(a) = r.line_start.filter(|a| *a <= extent) {
                for i in slices(a, r.line_end.unwrap_or(extent), extent) {
                    heat[i] += 1;
                }
            }
        }
    }
    FileRow {
        // a file is named by its path wherever one of its rows has it
        file: label(rows.iter().find(|r| r.path.is_some()).unwrap_or(&rows[0])),
        reads: rows.len() as i64,
        sessions: sessions.len() as i64,
        lines_read: lines.iter().filter_map(|l| l.lines).sum(),
        lines_reread: lines.iter().filter_map(|l| l.again).sum(),
        file_lines,
        extent,
        heat,
    }
}

/// The file reads of a dataset, with its `top` most read files.
pub fn analyze(reads: &[FileRead], top: usize) -> Reads {
    let text: Vec<&FileRead> = reads.iter().filter(|r| r.kind == "text").collect();
    let lines = read_lines(reads);
    let count = |f: &dyn Fn(&FileRead) -> bool| reads.iter().filter(|r| f(r)).count() as i64;
    let lines_read: i64 = lines.iter().filter_map(|l| l.lines).sum();
    let lines_reread: i64 = lines.iter().filter_map(|l| l.again).sum();

    // readers and files, in order of first appearance until they are ranked
    let mut readers: Vec<(&str, Vec<&FileRead>)> = Vec::new();
    let mut files: Vec<(&str, Vec<&FileRead>, Vec<ReadLines>)> = Vec::new();
    let mut reader_at: HashMap<&str, usize> = HashMap::new();
    let mut file_at: HashMap<&str, usize> = HashMap::new();
    for r in reads {
        let i = *reader_at.entry(r.reader.as_str()).or_insert_with(|| {
            readers.push((r.reader.as_str(), Vec::new()));
            readers.len() - 1
        });
        readers[i].1.push(r);
        let i = *file_at.entry(r.path_sha256.as_str()).or_insert_with(|| {
            files.push((r.path_sha256.as_str(), Vec::new(), Vec::new()));
            files.len() - 1
        });
        files[i].1.push(r);
    }
    for (r, l) in text.iter().zip(&lines) {
        files[file_at[r.path_sha256.as_str()]].2.push(*l);
    }

    let mut reader_rows: Vec<ReaderRow> = readers
        .iter()
        .map(|(reader, rows)| {
            let distinct: BTreeSet<&str> = rows.iter().map(|r| r.path_sha256.as_str()).collect();
            ReaderRow {
                reader: reader.to_string(),
                reads: rows.len() as i64,
                files: distinct.len() as i64,
                lines_read: read_lines(rows.iter().copied())
                    .iter()
                    .filter_map(|l| l.lines)
                    .sum(),
                share: ratio(rows.len() as i64, reads.len() as i64),
            }
        })
        .collect();
    reader_rows.sort_by(|a, b| b.reads.cmp(&a.reads).then(a.reader.cmp(&b.reader)));

    let mut file_rows: Vec<FileRow> = files
        .iter()
        .map(|(_, rows, lines)| file_row(rows, lines))
        .collect();
    file_rows
        .sort_by(|a, b| (b.reads, b.lines_read, &a.file).cmp(&(a.reads, a.lines_read, &b.file)));
    file_rows.truncate(top);

    Reads {
        reads: reads.len() as i64,
        files: files.len() as i64,
        text_reads: text.len() as i64,
        whole_file_reads: text.iter().filter(|r| r.whole_file).count() as i64,
        unchanged_reads: count(&|r| r.kind == "unchanged"),
        subagent_reads: count(&|r| r.unit.is_some()),
        reads_with_lines: lines.iter().filter(|l| l.lines.is_some()).count() as i64,
        lines_read,
        lines_reread,
        reread_share: ratio(lines_reread, lines_read),
        has_paths: reads.iter().any(|r| r.path.is_some()),
        readers: reader_rows,
        top_files: file_rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(session: &str, unit: Option<&str>, file: &str, ts: i64, lines: (i64, i64)) -> FileRead {
        FileRead {
            session_id: session.into(),
            unit: unit.map(String::from),
            ts,
            reader: "Read".into(),
            path_sha256: file.into(),
            kind: "text".into(),
            line_start: (lines.0 > 0).then_some(lines.0),
            line_end: (lines.1 > 0).then_some(lines.1),
            ..FileRead::default()
        }
    }

    fn totals(reads: &[FileRead]) -> (i64, i64) {
        let l = read_lines(reads);
        (
            l.iter().filter_map(|l| l.lines).sum(),
            l.iter().filter_map(|l| l.again).sum(),
        )
    }

    #[test]
    fn lines_shown_again_are_those_an_earlier_read_showed() {
        let reads = [
            read("s", None, "a", 1, (1, 100)),
            // 41 of these 61 lines were shown before
            read("s", None, "a", 2, (60, 120)),
            // all of them, by the two reads together
            read("s", None, "a", 3, (90, 110)),
            // another file, another session and a subagent start anew
            read("s", None, "b", 4, (1, 100)),
            read("t", None, "a", 5, (1, 100)),
            read("s", Some("agent-x"), "a", 6, (1, 100)),
        ];
        assert_eq!(totals(&reads), (100 + 61 + 21 + 300, 41 + 21));
        // order is by time, not by row
        let mut swapped = reads.clone();
        swapped.swap(0, 2);
        assert_eq!(totals(&swapped), totals(&reads));
    }

    #[test]
    fn a_read_to_an_unknown_end_counts_no_lines_but_shows_them() {
        let reads = [
            read("s", None, "a", 1, (30, 0)), // from line 30 to the end
            read("s", None, "a", 2, (1, 50)),
            read("s", None, "a", 3, (0, 0)), // lines not said
        ];
        let l = read_lines(&reads);
        assert_eq!(
            l[0],
            ReadLines {
                lines: None,
                again: None
            }
        );
        assert_eq!(
            l[1],
            ReadLines {
                lines: Some(50),
                again: Some(21)
            }
        );
        assert_eq!(l[2], ReadLines::default());
        // what returned nothing is no text read
        let mut unchanged = read("s", None, "a", 4, (1, 50));
        unchanged.kind = "unchanged".into();
        assert_eq!(read_lines(&[unchanged]).len(), 0);
    }

    #[test]
    fn heat_spreads_reads_over_the_file() {
        // a file of 400 lines: its first tenth read twice, its last line once
        let mut first = read("s", None, "a", 1, (1, 40));
        first.file_lines = Some(400);
        let reads = [
            first,
            read("s", None, "a", 2, (1, 40)),
            read("s", None, "a", 3, (400, 400)),
        ];
        let r = analyze(&reads, 10);
        let f = &r.top_files[0];
        assert_eq!((f.reads, f.sessions, f.extent), (3, 1, Some(400)));
        assert_eq!(f.heat.len(), HEAT_SLICES);
        assert_eq!(&f.heat[..5], [2, 2, 2, 2, 0]);
        assert_eq!(f.heat[HEAT_SLICES - 1], 1);
        assert_eq!((r.lines_read, r.lines_reread), (81, 40));
        // a short file: every line spans several slices, none stays empty
        let short = [read("s", None, "b", 1, (1, 10))];
        assert!(analyze(&short, 10).top_files[0]
            .heat
            .iter()
            .all(|&n| n == 1));
        // no line named: no strip, nor for a file only read whole
        for lines in [(0, 0), (1, 0)] {
            let none = [read("s", None, "c", 1, lines)];
            let f = &analyze(&none, 10).top_files[0];
            assert_eq!((f.extent, f.heat.len()), (None, 0));
            assert_eq!(f.file, "#c");
        }
        // read whole and in part: the whole read counts along the strip
        let both = [
            read("s", None, "d", 1, (1, 0)),
            read("s", None, "d", 2, (11, 20)),
        ];
        let f = &analyze(&both, 10).top_files[0];
        assert_eq!((f.extent, f.file_lines), (Some(20), None));
        assert_eq!((f.heat[0], f.heat[HEAT_SLICES - 1]), (1, 2));
        // a command asking for more than the file has: the strip is the
        // file a result knows, and what lies beyond it showed nothing
        let mut known = read("s", None, "e", 1, (1, 50));
        known.file_lines = Some(50);
        let mut over = read("s", None, "e", 2, (26, 400));
        over.lines_from = Some("input".into());
        let mut beyond = read("s", None, "e", 3, (300, 400));
        beyond.lines_from = Some("input".into());
        let f = &analyze(&[known, over, beyond], 10).top_files[0];
        assert_eq!((f.extent, f.file_lines), (Some(50), Some(50)));
        assert_eq!((f.heat[0], f.heat[HEAT_SLICES - 1]), (1, 2));
    }
}
