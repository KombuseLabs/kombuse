//! Renderers over `Report`. Each one is a pure function of the report.

pub mod html;
pub mod markdown;
pub mod table;
pub mod text;

use crate::analyze::Report;
use crate::util::{fmt_hours, fmt_int, fmt_ms, fmt_pct, ratio, spark};

/// Text lines shared by the text and Markdown renderers.
pub(crate) fn week_grid(r: &Report) -> Vec<String> {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let mut out = vec!["     0     3     6     9     12    15    18    21".to_string()];
    for (i, row) in r.week_hours.iter().enumerate() {
        out.push(format!("{}  {}", DAYS[i], spark(row)));
    }
    out
}

pub(crate) fn week_max(r: &Report) -> i64 {
    r.week_hours
        .iter()
        .flat_map(|row| row.iter())
        .copied()
        .max()
        .unwrap_or(0)
}

pub(crate) fn peak_day(r: &Report) -> Option<String> {
    r.days
        .iter()
        .max_by(|a, b| a.active_ms.cmp(&b.active_ms).then(b.date.cmp(&a.date)))
        .filter(|d| d.cycles > 0)
        .map(|d| {
            format!(
                "{}: {} cycles, {} active",
                d.date,
                d.cycles,
                fmt_ms(d.active_ms)
            )
        })
}

/// The file reads in one sentence, for the text and Markdown renderers.
pub(crate) fn reads_line(x: &crate::reads::Reads) -> String {
    format!(
        "{} reads of {} files; {} lines over the {} of {} text reads that name them, {} of the \
         lines read again; {} of text reads ask for the whole file; {} by subagents{}",
        fmt_int(x.reads),
        fmt_int(x.files),
        fmt_int(x.lines_read),
        fmt_int(x.reads_with_lines),
        fmt_int(x.text_reads),
        fmt_pct(x.reread_share),
        fmt_pct(ratio(x.whole_file_reads, x.text_reads)),
        fmt_pct(ratio(x.subagent_reads, x.reads)),
        match x.unchanged_reads {
            0 => String::new(),
            n => format!("; {} answered \"unchanged\"", fmt_int(n)),
        }
    )
}

/// What the line counts of file reads leave out, for every renderer.
pub(crate) const READS_CAVEAT: &str = "A shell command counts the lines it asks for, which the \
    file may not have. Lines count as read again when an earlier read had shown them to the same \
    transcript (a session's own or one subagent's), whatever was edited or compacted in between. \
    Line numbers are those at the time of each read.";

/// Where in a file its reads fall, as a sparkline over the lines the reads
/// reach (the file's length where a result states it).
pub(crate) fn heat_line(f: &crate::reads::FileRow) -> String {
    match f.extent {
        Some(n) => format!("{} 1–{}", spark(&f.heat), fmt_int(n)),
        None => "-".to_string(),
    }
}

pub(crate) fn coverage_line(r: &Report) -> String {
    match (&r.totals.first_activity, &r.totals.last_activity) {
        (Some(a), Some(b)) => format!("{} to {} ({})", a, b, r.dataset.local_tz),
        _ => "no sessions selected".to_string(),
    }
}

pub(crate) fn duty_cycle(r: &Report) -> String {
    let t = &r.totals;
    if t.wall_ms == 0 {
        return "0h".into();
    }
    format!(
        "{} of {} wall ({:.0}%)",
        fmt_hours(t.agent_active_ms),
        fmt_hours(t.wall_ms),
        100.0 * t.agent_active_ms as f64 / t.wall_ms as f64
    )
}
