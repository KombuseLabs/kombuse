//! File reads: the files a tool call showed the agent, and which lines
//! ([`FileReadRow`]).
//!
//! A read is known from one of two places.
//!
//! Claude Code's `Read` tool names the file in its input (`file_path`,
//! absolute; `offset` and `limit` in lines) and says on the result what came
//! back. Seen on CLI 2.1.245–2.1.322 (2026-11), keys and types only:
//!
//! - In a main transcript the entry carrying the result has a
//!   `toolUseResult` object: `{type: "text", file: {filePath, content,
//!   numLines, startLine, totalLines}}` (sometimes with
//!   `truncatedByTokenCap`) for text, `{type: "image", file: {base64, ...}}`
//!   for an image, `{type: "file_unchanged", file: {filePath}}` when the CLI
//!   answers a repeated read of an unchanged file with a note instead of the
//!   content. An error result has a string there.
//! - Entries of a subagent transcript carry no `toolUseResult`. The result
//!   text of a text read is the lines, each `<number>\t<line>`, which give
//!   the range but not the file's length; an image is an `image` block.
//! - Every result of a `Read` sat alone in its entry; `toolUseResult`
//!   describes one result, so an entry carrying several says nothing about
//!   any of them.
//!
//! Every other read is a shell command that prints a file, in a Claude Code
//! `Bash` call or a Codex command item: `cat`, `sed -n '<a>,<b>p'`, `head`,
//! `tail`, `nl`, alone or piped into each other (`nl -ba f | sed -n
//! '10,40p'`, `cat f | head -50`). `command_reads` finds them with a
//! deliberately small reading of the shell's grammar: it names a read only
//! where the command line itself says which file, and which lines only where
//! it says those. A command it cannot follow gives no row: a variable or a
//! glob in the command, a loop, input from a here-document, output sent to
//! a file or through a command that drops or rewrites lines (`grep`, `awk`).
//! A substitution, a subshell or a quote that does not close ends the
//! reading: what follows could be read wrongly, so it is not read at all.
//! Missing a read is acceptable, inventing one is not.
//!
//! The forms were taken from the commands of real Claude Code 2.1.245–2.1.322
//! and Codex 0.158–0.166 sessions (2026-11), where `sed -n '<a>,<b>p' <file>`
//! and `cat <file>` are the bulk of them.

use std::collections::HashMap;

use serde_json::Value;

use crate::session::{FileReadRow, Provenance, ToolCallRow};
use crate::util::sha256_hex;

/// A line range, 1-based and inclusive; `end` None runs to the end of the
/// file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Lines {
    pub start: i64,
    pub end: Option<i64>,
}

const WHOLE: Lines = Lines {
    start: 1,
    end: None,
};

/// One file a shell command prints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommandRead {
    /// `cat` | `sed` | `head` | `tail` | `nl`
    pub reader: &'static str,
    /// Where the `cd`s before the command lead, as written; None in the
    /// directory the command line starts in.
    pub dir: Option<String>,
    /// The file as written.
    pub path: String,
    /// None when the command line does not say which lines (`tail -n 20`,
    /// a byte count).
    pub lines: Option<Lines>,
}

// ---------------------------------------------------------------------------
// Shell command lines
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Tok {
    /// A word with its quotes removed. `plain` is false when it holds
    /// something the shell would expand (`$`, a backtick, a glob, braces, a
    /// leading `~`): its text is then not what the command gets.
    Word { text: String, plain: bool },
    /// `|`, `|&`
    Pipe,
    /// `&&`, `||`, `;`, `&`, a newline: the end of a pipeline
    End,
    /// `>`, `>>`, `&>` of file descriptor `fd`; `dup` for `>&`
    Out { fd: u32, dup: bool },
    /// `<`, `<<<`: the next word is where the input comes from
    In,
    /// `<<`: the input is a here-document (whose lines are skipped)
    Here,
    /// Where the reading ends: a parenthesis (a subshell, a substitution, a
    /// function), a backtick, `$(` inside double quotes, a quote that does
    /// not close. Inside them quoting starts anew, so what follows could be
    /// taken for commands that are text.
    Stop,
}

/// The word being read.
#[derive(Default)]
struct Word {
    text: String,
    /// Quotes begin a word, even an empty one.
    begun: bool,
    expands: bool,
}

impl Word {
    fn push(&mut self, c: char) {
        self.begun = true;
        self.text.push(c);
    }

    /// A character the shell would expand.
    fn expand(&mut self, c: char) {
        self.expands = true;
        self.push(c);
    }

    fn end(&mut self, toks: &mut Vec<Tok>) {
        if self.begun {
            toks.push(Tok::Word {
                text: std::mem::take(&mut self.text),
                plain: !self.expands,
            });
        }
        (self.begun, self.expands) = (false, false);
    }

    /// The file descriptor written right before a redirection (`2>`), which
    /// is then no word.
    fn fd(&mut self) -> Option<u32> {
        let digits = self.begun && !self.expands && self.text.bytes().all(|b| b.is_ascii_digit());
        let fd = digits.then(|| self.text.parse().ok()).flatten()?;
        self.text.clear();
        self.begun = false;
        Some(fd)
    }
}

type Chars<'s> = std::iter::Peekable<std::str::Chars<'s>>;

/// The word that ends a here-document, after `<<` or `<<-`: quotes removed.
fn delimiter(chars: &mut Chars) -> String {
    while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
    let mut word = String::new();
    while let Some(c) = chars.next_if(|c| !" \t\n;|&<>()".contains(*c)) {
        match c {
            '\'' | '"' => word.extend(chars.by_ref().take_while(|q| *q != c)),
            '\\' => word.extend(chars.next()),
            c => word.push(c),
        }
    }
    word
}

/// Skips the lines of a here-document, its closing line included (to the
/// end of the input when none closes it).
fn skip_document(chars: &mut Chars, delimiter: &str, strip_tabs: bool) {
    loop {
        let mut line = String::new();
        let mut last = true;
        for c in chars.by_ref() {
            if c == '\n' {
                last = false;
                break;
            }
            line.push(c);
        }
        let mut text = line.trim_end_matches('\r');
        if strip_tabs {
            text = text.trim_start_matches('\t');
        }
        if last || text == delimiter {
            return;
        }
    }
}

/// The tokens of a command line, up to where the reading ends
/// ([`Tok::Stop`], then the last token). The lines of here-documents are
/// left out.
fn lex(script: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut chars = script.chars().peekable();
    let mut word = Word::default();
    // the here-documents of the current line, whose lines follow it
    let mut documents: Vec<(String, bool)> = Vec::new();
    macro_rules! stop {
        () => {{
            toks.push(Tok::Stop);
            return toks;
        }};
    }
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' => word.end(&mut toks),
            '\n' => {
                word.end(&mut toks);
                toks.push(Tok::End);
                for (delimiter, strip_tabs) in documents.drain(..) {
                    skip_document(&mut chars, &delimiter, strip_tabs);
                }
            }
            '#' if !word.begun => {
                while chars.peek().is_some_and(|&c| c != '\n') {
                    chars.next();
                }
            }
            '\'' => {
                word.begun = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => stop!(),
                    }
                }
            }
            '"' => {
                word.begun = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some('\n') => {}
                            Some(c @ ('"' | '\\' | '$' | '`')) => word.push(c),
                            Some(c) => {
                                word.push('\\');
                                word.push(c);
                            }
                            None => stop!(),
                        },
                        Some('$') if chars.peek() != Some(&'(') => word.expand('$'),
                        Some('$' | '`') | None => stop!(),
                        Some(c) => word.push(c),
                    }
                }
            }
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(c) => word.push(c),
            },
            '$' | '*' | '?' | '[' | '{' | '}' => word.expand(c),
            '~' if !word.begun => word.expand(c),
            '(' | ')' | '`' => stop!(),
            '|' => {
                word.end(&mut toks);
                if chars.next_if_eq(&'|').is_some() {
                    toks.push(Tok::End);
                } else {
                    chars.next_if_eq(&'&');
                    toks.push(Tok::Pipe);
                }
            }
            ';' => {
                word.end(&mut toks);
                while chars.next_if_eq(&';').is_some() {}
                toks.push(Tok::End);
            }
            '&' => {
                word.end(&mut toks);
                if chars.next_if_eq(&'>').is_some() {
                    chars.next_if_eq(&'>');
                    toks.push(Tok::Out { fd: 1, dup: false });
                } else {
                    chars.next_if_eq(&'&');
                    toks.push(Tok::End);
                }
            }
            '>' | '<' => {
                let fd = word.fd();
                word.end(&mut toks);
                if c == '>' {
                    let dup = chars.next_if_eq(&'&').is_some();
                    if !dup && chars.next_if_eq(&'>').is_none() {
                        chars.next_if_eq(&'|');
                    }
                    toks.push(Tok::Out {
                        fd: fd.unwrap_or(1),
                        dup,
                    });
                } else if chars.next_if_eq(&'<').is_none() {
                    chars.next_if_eq(&'&');
                    toks.push(Tok::In);
                } else if chars.next_if_eq(&'<').is_some() {
                    toks.push(Tok::In); // a here-string: the next word
                } else {
                    let strip_tabs = chars.next_if_eq(&'-').is_some();
                    match delimiter(&mut chars) {
                        d if d.is_empty() => stop!(),
                        d => documents.push((d, strip_tabs)),
                    }
                    toks.push(Tok::Here);
                }
            }
            c => word.push(c),
        }
    }
    word.end(&mut toks);
    toks
}

/// One command of a pipeline: its words, and whether it reads its input
/// from a file or sends its output anywhere but on.
struct Stage<'t> {
    /// None when a word is not plain.
    words: Option<Vec<&'t str>>,
    redirected: bool,
}

fn stage(toks: &[Tok]) -> Stage<'_> {
    let mut words = Some(Vec::new());
    let mut redirected = false;
    let mut target = false; // the next word is a redirection's target
    for t in toks {
        match t {
            Tok::Word { .. } if target => target = false,
            Tok::Word { text, plain } => match &mut words {
                Some(w) if *plain => w.push(text.as_str()),
                _ => words = None,
            },
            Tok::Out { fd, dup } => {
                target = true;
                redirected |= *fd == 1 && !dup;
            }
            Tok::In => {
                target = true;
                redirected = true;
            }
            Tok::Here => redirected = true,
            _ => {}
        }
    }
    Stage { words, redirected }
}

/// The files the commands of a shell command line print, in order, with the
/// lines of each where the command line says them. See the module docs for
/// what is read and what is left out.
pub(crate) fn command_reads(script: &str) -> Vec<CommandRead> {
    let mut out = Vec::new();
    let toks = lex(script);
    let mut dir: Option<String> = None;
    for pipeline in toks.split(|t| *t == Tok::End) {
        if pipeline.last() == Some(&Tok::Stop) {
            break;
        }
        let stages: Vec<Stage> = pipeline.split(|t| *t == Tok::Pipe).map(stage).collect();
        let changes_dir = matches!(
            pipeline.first(),
            Some(Tok::Word { text, plain: true }) if matches!(text.as_str(), "cd" | "pushd" | "popd")
        );
        if changes_dir && stages.len() == 1 {
            match stages[0].words.as_deref() {
                Some(["cd", to]) if *to != "-" => {
                    dir = Some(join(dir.as_deref(), to));
                    continue;
                }
                _ => break, // somewhere this reading can not follow
            }
        }
        if stages.iter().any(|s| s.redirected) {
            continue;
        }
        let Some(mut source) = stages[0].words.as_deref().and_then(source) else {
            continue;
        };
        let kept = stages[1..]
            .iter()
            .all(|s| match s.words.as_deref().and_then(filter) {
                Some(f) => source.apply(f),
                None => false,
            });
        if !kept {
            continue;
        }
        for file in &source.files {
            for lines in &source.ranges {
                out.push(CommandRead {
                    reader: source.reader,
                    dir: dir.clone(),
                    path: file.to_string(),
                    lines: *lines,
                });
            }
        }
    }
    out
}

/// What the first command of a pipeline prints: files, and of each the
/// same ranges.
struct Source<'t> {
    reader: &'static str,
    files: Vec<&'t str>,
    ranges: Vec<Option<Lines>>,
}

/// What a later command of a pipeline keeps of the lines it is given.
enum Filter {
    /// every line (`cut -c`, `cat`, `nl`)
    All,
    /// the first n
    Head(i64),
    /// from line k on
    From(i64),
    /// the last n
    Last(i64),
    /// these ranges
    Ranges(Vec<Lines>),
    /// some, not said in lines (a byte count)
    Unknown,
}

fn source<'t>(words: &[&'t str]) -> Option<Source<'t>> {
    let (&name, args) = words.split_first()?;
    let (reader, files, ranges): (&'static str, _, Vec<Option<Lines>>) = match name {
        "cat" => ("cat", cat_args(args)?, vec![Some(WHOLE)]),
        "nl" => ("nl", nl_args(args)?, vec![Some(WHOLE)]),
        "head" => {
            let (count, files) = head_args(args)?;
            let lines = match count {
                Count::First(0) => return None,
                Count::First(n) => Some(Lines {
                    start: 1,
                    end: Some(n),
                }),
                _ => None,
            };
            ("head", files, vec![lines])
        }
        "tail" => {
            let (count, files) = tail_args(args)?;
            let lines = match count {
                Count::From(k) => Some(Lines {
                    start: k.max(1),
                    end: None,
                }),
                _ => None,
            };
            ("tail", files, vec![lines])
        }
        "sed" => {
            let sed = sed_args(args)?;
            // line numbers run on across files unless `-s` is given
            let ranges = if sed.files.len() > 1 && !sed.separate {
                vec![None]
            } else {
                sed.ranges.into_iter().map(Some).collect()
            };
            ("sed", sed.files, ranges)
        }
        _ => return None,
    };
    (!files.is_empty()).then_some(Source {
        reader,
        files,
        ranges,
    })
}

fn filter(words: &[&str]) -> Option<Filter> {
    let (&name, args) = words.split_first()?;
    // a filter reads the pipe: one that names files is something else
    let no_files = |files: Vec<&str>| files.is_empty().then_some(());
    match name {
        "cat" => no_files(cat_args(args)?).map(|()| Filter::All),
        "nl" => no_files(nl_args(args)?).map(|()| Filter::All),
        "cut" => match args {
            ["-c", _] => Some(Filter::All),
            [one] if one.starts_with("-c") && one.len() > 2 => Some(Filter::All),
            _ => None,
        },
        "head" => {
            let (count, files) = head_args(args)?;
            no_files(files)?;
            match count {
                Count::First(0) => None,
                Count::First(n) => Some(Filter::Head(n)),
                _ => Some(Filter::Unknown),
            }
        }
        "tail" => {
            let (count, files) = tail_args(args)?;
            no_files(files)?;
            Some(match count {
                Count::From(k) => Filter::From(k.max(1)),
                Count::Last(n) => Filter::Last(n),
                _ => Filter::Unknown,
            })
        }
        "sed" => {
            let sed = sed_args(args)?;
            no_files(sed.files)?;
            Some(Filter::Ranges(sed.ranges))
        }
        _ => None,
    }
}

/// Lines `r` of the lines `of`: `sed -n '2,3p'` of lines 10–20 is 11–12.
/// None when `of` ends before they begin.
fn within(of: Lines, r: Lines) -> Option<Lines> {
    let start = of.start + r.start - 1;
    let end = match (of.end, r.end.map(|e| of.start + e - 1)) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    (end.is_none_or(|e| e >= start)).then_some(Lines { start, end })
}

impl Source<'_> {
    /// Narrows the ranges to what `f` keeps; false when nothing is left.
    /// A filter sees one stream: of several files or ranges it keeps lines
    /// this reading can not place, so their lines are no longer known.
    fn apply(&mut self, f: Filter) -> bool {
        if matches!(f, Filter::All) {
            return true;
        }
        let one = match (self.files.len(), self.ranges.as_slice()) {
            (1, [Some(lines)]) => Some(*lines),
            _ => None,
        };
        let first = |n| Lines {
            start: 1,
            end: Some(n),
        };
        let kept: Vec<Option<Lines>> = match (f, one) {
            (Filter::Head(n), Some(of)) => vec![within(of, first(n))],
            (Filter::From(k), Some(of)) => vec![within(
                of,
                Lines {
                    start: k,
                    end: None,
                },
            )],
            (Filter::Last(n), Some(of)) if of.end.is_some() => {
                let end = of.end.unwrap_or_default();
                vec![Some(Lines {
                    start: of.start.max(end - n + 1),
                    end: Some(end),
                })]
            }
            (Filter::Ranges(ranges), Some(of)) => {
                ranges.into_iter().map(|r| within(of, r)).collect()
            }
            _ => {
                self.ranges = vec![None];
                return true;
            }
        };
        // a range that begins after the lines end prints nothing
        self.ranges = kept.into_iter().filter(Option::is_some).collect();
        !self.ranges.is_empty()
    }
}

/// `cat`'s files; its options take no value.
fn cat_args<'t>(args: &[&'t str]) -> Option<Vec<&'t str>> {
    let mut files = Vec::new();
    let mut options = true;
    for &a in args {
        match a {
            "--" if options => options = false,
            "-" => return None, // standard input
            _ if options && a.starts_with('-') => {
                if !a[1..].chars().all(|c| "AbeEnstTuv".contains(c)) {
                    return None;
                }
            }
            _ => files.push(a),
        }
    }
    Some(files)
}

/// `nl`'s files; most of its options take a value, attached or not.
fn nl_args<'t>(args: &[&'t str]) -> Option<Vec<&'t str>> {
    let mut files = Vec::new();
    let mut args = args.iter();
    while let Some(&a) = args.next() {
        match a.strip_prefix('-') {
            None => files.push(a),
            Some("") => return None,
            Some("p") => {}
            Some(opt) if opt.starts_with(|c| "bdfhilnsvw".contains(c)) => {
                if opt.len() == 1 {
                    args.next()?;
                }
            }
            Some(_) => return None,
        }
    }
    Some(files)
}

/// How many lines `head` or `tail` is asked for.
enum Count {
    /// the first n lines
    First(i64),
    /// the last n lines
    Last(i64),
    /// from line k on (`tail -n +k`)
    From(i64),
    /// not said in lines (a byte count, `head -n -5`)
    Other,
}

fn head_args<'t>(args: &[&'t str]) -> Option<(Count, Vec<&'t str>)> {
    let first = |v: &str| match v.parse::<i64>() {
        Ok(n) if n >= 0 => Some(Count::First(n)),
        Ok(_) => Some(Count::Other),
        Err(_) => None,
    };
    counted(args, Count::First(10), first)
}

fn tail_args<'t>(args: &[&'t str]) -> Option<(Count, Vec<&'t str>)> {
    let last = |v: &str| match v.strip_prefix('+') {
        Some(k) => k.parse().ok().map(Count::From),
        None => v.trim_start_matches('-').parse().ok().map(Count::Last),
    };
    if args
        .iter()
        .any(|a| matches!(*a, "-f" | "-F") || a.starts_with("--follow") || *a == "--retry")
    {
        return None; // follows the file: no bounded read
    }
    match args {
        // the historic `tail +k`
        [k, rest @ ..] if k.starts_with('+') && k.len() > 1 => {
            let (_, files) = counted(rest, Count::Other, last)?;
            Some((last(k)?, files))
        }
        _ => counted(args, Count::Last(10), last),
    }
}

/// The options `head` and `tail` share: `-n <v>`, `-n<v>`, `--lines=<v>`,
/// `-<digits>`, `-c` and `--bytes` (bytes, not lines), `-q` and `-v`.
fn counted<'t>(
    args: &[&'t str],
    default: Count,
    lines: impl Fn(&str) -> Option<Count>,
) -> Option<(Count, Vec<&'t str>)> {
    let mut count = default;
    let mut files = Vec::new();
    let mut options = true;
    let mut args = args.iter();
    while let Some(&a) = args.next() {
        if !options || !a.starts_with('-') {
            files.push(a);
            continue;
        }
        match a {
            "--" => options = false,
            "-" => return None, // standard input
            "-n" | "--lines" => count = lines(args.next()?)?,
            "-c" | "--bytes" => {
                args.next()?;
                count = Count::Other;
            }
            "-q" | "-v" | "-z" | "--quiet" | "--silent" | "--verbose" => {}
            _ => {
                count = if let Some(v) = a.strip_prefix("--lines=") {
                    lines(v)?
                } else if a.starts_with("--bytes=") || a.starts_with("-c") {
                    Count::Other
                } else if let Some(v) = a.strip_prefix("-n") {
                    lines(v)?
                } else if a[1..].bytes().all(|b| b.is_ascii_digit()) {
                    lines(&a[1..])?
                } else {
                    return None;
                }
            }
        }
    }
    Some((count, files))
}

struct Sed<'t> {
    ranges: Vec<Lines>,
    /// `-s`: line numbers start anew in every file
    separate: bool,
    files: Vec<&'t str>,
}

/// A `sed -n` that only prints line ranges; None for any other `sed`.
fn sed_args<'t>(args: &[&'t str]) -> Option<Sed<'t>> {
    let (mut quiet, mut separate, mut options) = (false, false, true);
    let mut scripts: Vec<&str> = Vec::new();
    let mut explicit = false; // scripts come from -e: every other word is a file
    let mut files = Vec::new();
    let mut args = args.iter();
    while let Some(&a) = args.next() {
        if !options || !a.starts_with('-') || a == "-" {
            if a == "-" {
                return None;
            }
            if scripts.is_empty() && !explicit {
                scripts.push(a);
            } else {
                files.push(a);
            }
            continue;
        }
        if let Some(long) = a.strip_prefix("--") {
            match long {
                "" => options = false,
                "quiet" | "silent" => quiet = true,
                "separate" => separate = true,
                "regexp-extended" | "posix" | "unbuffered" | "sandbox" => {}
                _ => {
                    // --in-place, --file and the like are no plain print
                    scripts.push(long.strip_prefix("expression=")?);
                    explicit = true;
                }
            }
            continue;
        }
        for (i, c) in a.char_indices().skip(1) {
            match c {
                'n' => quiet = true,
                's' => separate = true,
                'E' | 'r' | 'u' | 'z' => {}
                'e' => {
                    let rest = &a[i + 1..];
                    explicit = true;
                    scripts.push(if rest.is_empty() { *args.next()? } else { rest });
                    break;
                }
                _ => return None, // -i edits, -f reads a script file
            }
        }
    }
    if !quiet {
        return None; // without -n every line is printed, changed or not
    }
    let mut ranges = Vec::new();
    for script in scripts {
        ranges.extend(sed_ranges(script)?);
    }
    (!ranges.is_empty()).then_some(Sed {
        ranges,
        separate,
        files,
    })
}

/// The line ranges a sed script prints when it is nothing but `<a>,<b>p`
/// commands (`<a>p`, `<a>,$p`, `<a>,+<n>p`), separated by `;` or newlines,
/// with an optional `<n>q` after them that stops at line n.
fn sed_ranges(script: &str) -> Option<Vec<Lines>> {
    let number = |s: &str| s.parse::<i64>().ok().filter(|n| *n >= 1);
    let mut ranges: Vec<Lines> = Vec::new();
    let mut quit: Option<i64> = None;
    for cmd in script.split([';', '\n']) {
        let cmd = cmd.trim();
        if cmd.is_empty() {
            continue;
        }
        if let Some(n) = cmd.strip_suffix('q') {
            quit = Some(number(n.trim_end())?);
            continue;
        }
        if quit.is_some() {
            return None; // a print after the quit: which lines depends on both
        }
        let address = cmd.strip_suffix('p')?.trim_end();
        let lines = match address.split_once(',') {
            None => {
                let a = number(address)?;
                Lines {
                    start: a,
                    end: Some(a),
                }
            }
            Some((a, b)) => {
                let start = number(a.trim())?;
                let end = match b.trim() {
                    "$" => None,
                    b => Some(match b.strip_prefix('+') {
                        Some(n) => start + n.parse::<i64>().ok().filter(|n| *n >= 0)?,
                        // an end before the start prints the start line
                        None => number(b)?.max(start),
                    }),
                };
                Lines { start, end }
            }
        };
        ranges.push(lines);
    }
    if let Some(q) = quit {
        ranges.retain(|r| r.start <= q);
        for r in &mut ranges {
            r.end = Some(r.end.map_or(q, |e| e.min(q)));
        }
    }
    Some(ranges)
}

/// `path` in directory `base`, with `.` and `..` segments resolved by name
/// alone (no file system: a `..` after a link is not followed). A relative
/// path without a base stays relative.
pub(crate) fn join(base: Option<&str>, path: &str) -> String {
    let full = match base {
        Some(base) if !path.starts_with('/') => format!("{base}/{path}"),
        _ => path.to_string(),
    };
    let absolute = full.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in full.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                _ if absolute => {}
                _ => parts.push(".."),
            },
            _ => parts.push(part),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// The call a read belongs to: what all its rows repeat.
pub(crate) struct ReadAt<'a> {
    pub tool_call_id: &'a str,
    pub session_id: &'a str,
    pub cycle_id: Option<&'a str>,
    pub ts: i64,
    pub is_sidechain: bool,
    pub source: &'a Provenance,
    /// Whether rows carry the path itself.
    pub include_text: bool,
}

/// What a read asked for and returned, as far as the transcript says.
struct Returned {
    kind: String,
    lines: Option<Lines>,
    file_lines: Option<i64>,
    lines_from: Option<&'static str>,
    /// The call asks for the whole file, not a part of it.
    whole_file: bool,
}

impl ReadAt<'_> {
    fn row(&self, reader: &'static str, path: &str, returned: Returned) -> FileReadRow {
        FileReadRow {
            tool_call_id: self.tool_call_id.to_string(),
            session_id: self.session_id.to_string(),
            cycle_id: self.cycle_id.map(String::from),
            ts: self.ts,
            is_sidechain: self.is_sidechain,
            reader,
            path_sha256: sha256_hex(path.as_bytes()),
            path: self.include_text.then(|| path.to_string()),
            ext: std::path::Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase()),
            kind: returned.kind,
            line_start: returned.lines.map(|l| l.start),
            line_end: returned.lines.and_then(|l| l.end),
            file_lines: returned.file_lines,
            lines_from: returned.lines_from,
            whole_file: returned.whole_file,
            source: self.source.clone(),
        }
    }

    /// The rows of a shell command that ran in `cwd` and ended well.
    pub(crate) fn command(&self, rows: &mut Vec<FileReadRow>, script: &str, cwd: Option<&str>) {
        self.reads(rows, &command_reads(script), cwd);
    }

    /// One explicit file-read tool call (such as Antigravity's `read_file`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn explicit(
        &self,
        rows: &mut Vec<FileReadRow>,
        reader: &'static str,
        path: &str,
        kind: &str,
        lines: Option<Lines>,
        file_lines: Option<i64>,
        lines_from: Option<&'static str>,
        whole_file: bool,
    ) {
        rows.push(self.row(
            reader,
            path,
            Returned {
                kind: kind.into(),
                lines,
                file_lines,
                lines_from,
                whole_file,
            },
        ));
    }

    fn reads(&self, rows: &mut Vec<FileReadRow>, reads: &[CommandRead], cwd: Option<&str>) {
        for read in reads {
            let dir = match &read.dir {
                Some(dir) => Some(join(cwd, dir)),
                None => cwd.map(String::from),
            };
            let returned = Returned {
                kind: "text".into(),
                lines: read.lines,
                file_lines: None,
                lines_from: read.lines.map(|_| "input"),
                whole_file: read.lines == Some(WHOLE),
            };
            rows.push(self.row(read.reader, &join(dir.as_deref(), &read.path), returned));
        }
    }
}

/// The note Claude Code returns instead of a file's content when the file
/// has not changed since the session last read it (CLI 2.1.245: "Wasted
/// call — file unchanged since your last Read. ..."). Only needed where no
/// `toolUseResult` says so: in subagent transcripts.
const UNCHANGED_NOTE: &str = "file unchanged since your last Read";

/// The lines a `Read` is asked for: from `offset` (1-based) for `limit`
/// lines, the whole file without them.
fn asked(input: Option<&Value>) -> Lines {
    let int = |k: &str| input.and_then(|i| i.get(k)).and_then(Value::as_i64);
    let start = int("offset").unwrap_or(1).max(1);
    Lines {
        start,
        end: int("limit").filter(|n| *n >= 1).map(|n| start + n - 1),
    }
}

/// The range the line numbers of a `Read` result text span: its leading
/// lines of the form `<number>\t<line>`, numbered consecutively.
fn numbered(text: &str) -> Option<Lines> {
    let mut range: Option<(i64, i64)> = None;
    for line in text.split('\n') {
        let line = line.trim_start_matches(' ');
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || line.as_bytes().get(digits) != Some(&b'\t') {
            break;
        }
        let Ok(n) = line[..digits].parse::<i64>() else {
            break;
        };
        range = match range {
            None => Some((n, n)),
            Some((first, last)) if n == last + 1 => Some((first, n)),
            _ => break,
        };
    }
    range.map(|(start, end)| Lines {
        start,
        end: Some(end),
    })
}

/// What a `Read` returned: `stated` is the entry's `toolUseResult` when it
/// describes this result, `text` the result's text, `has_image` whether the
/// result holds an image block.
fn read_returned(
    input: Option<&Value>,
    stated: Option<&Value>,
    text: &str,
    has_image: bool,
) -> Returned {
    // neither a line range nor pages (of a PDF)
    let whole_file = asked(input) == WHOLE && input.and_then(|i| i.get("pages")).is_none();
    let returned = |kind: &str, lines: Option<Lines>, lines_from: Option<&'static str>| Returned {
        kind: kind.into(),
        lines,
        file_lines: None,
        lines_from,
        whole_file,
    };
    let as_asked = |kind: &str| returned(kind, Some(asked(input)), Some("input"));
    let stated = stated.filter(|s| s.is_object());
    match stated.and_then(|s| s.get("type")).and_then(Value::as_str) {
        Some("text") => {
            let int = |k: &str| stated?.get("file")?.get(k)?.as_i64();
            match (int("startLine"), int("numLines")) {
                (Some(start), Some(n)) => Returned {
                    file_lines: int("totalLines"),
                    ..returned(
                        "text",
                        (n >= 1).then_some(Lines {
                            start,
                            end: Some(start + n - 1),
                        }),
                        Some("result"),
                    )
                },
                _ => as_asked("text"),
            }
        }
        Some("file_unchanged") => as_asked("unchanged"),
        Some(other) => returned(other, None, None),
        None => match numbered(text) {
            Some(lines) => returned("text", Some(lines), Some("numbered")),
            None if has_image => returned("image", None, None),
            None if text.contains(UNCHANGED_NOTE) => as_asked("unchanged"),
            None => as_asked("text"),
        },
    }
}

/// What a tool call reads, from its input.
enum Asked {
    /// A `Read`: its `file_path` and input.
    Tool {
        path: String,
        input: Option<Value>,
    },
    Command(Vec<CommandRead>),
}

/// The reads of a Claude Code session, gathered while its entries pass: a
/// call names the file, its result says what came back, and only a call
/// with a result that is no error has read anything.
#[derive(Default)]
pub(crate) struct ClaudeReads {
    /// (index into `tool_calls`, what the call reads, what a `Read`
    /// returned once its result is in), in call order
    calls: Vec<(usize, Asked, Option<Returned>)>,
    by_call: HashMap<usize, usize>,
}

impl ClaudeReads {
    /// Notes the `tool_use` that becomes `tool_calls[ti]`.
    pub(crate) fn call(&mut self, ti: usize, name: &str, input: Option<&Value>) {
        let field = |k: &str| input.and_then(|i| i.get(k));
        let asked = match name {
            "Read" => match field("file_path").and_then(Value::as_str) {
                Some(path) => Asked::Tool {
                    path: join(None, path),
                    input: input.cloned(),
                },
                None => return,
            },
            // a background command's output is not its result
            "Bash" if field("run_in_background").and_then(Value::as_bool) != Some(true) => {
                let reads = field("command")
                    .and_then(Value::as_str)
                    .map(command_reads)
                    .unwrap_or_default();
                if reads.is_empty() {
                    return;
                }
                Asked::Command(reads)
            }
            _ => return,
        };
        self.by_call.insert(ti, self.calls.len());
        self.calls.push((ti, asked, None));
    }

    /// Notes the result of `tool_calls[ti]`, one that is no error and no
    /// denial. See [`read_returned`] for the arguments.
    pub(crate) fn result(
        &mut self,
        ti: usize,
        stated: Option<&Value>,
        text: &str,
        has_image: bool,
    ) {
        let Some(&at) = self.by_call.get(&ti) else {
            return;
        };
        let (_, asked, returned) = &mut self.calls[at];
        *returned = Some(match asked {
            Asked::Tool { input, .. } => read_returned(input.as_ref(), stated, text, has_image),
            // a command's rows say all there is: that it returned
            Asked::Command(_) => Returned {
                kind: "text".into(),
                lines: None,
                file_lines: None,
                lines_from: None,
                whole_file: false,
            },
        });
    }

    /// The rows of every call that returned, in call order.
    pub(crate) fn rows(self, tool_calls: &[ToolCallRow], include_text: bool) -> Vec<FileReadRow> {
        let mut rows = Vec::new();
        for (ti, asked, returned) in self.calls {
            let Some(returned) = returned else {
                continue;
            };
            let tc = &tool_calls[ti];
            let at = ReadAt {
                tool_call_id: &tc.tool_call_id,
                session_id: &tc.session_id,
                cycle_id: tc.cycle_id.as_deref(),
                ts: tc.ts,
                is_sidechain: tc.is_sidechain,
                source: &tc.source,
                include_text,
            };
            match asked {
                Asked::Tool { path, .. } => rows.push(at.row("Read", &path, returned)),
                Asked::Command(reads) => at.reads(&mut rows, &reads, tc.cwd.as_deref()),
            }
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `reader path start-end` per read; `?` for lines not known, `$` for
    /// the end of the file.
    fn reads(script: &str) -> Vec<String> {
        command_reads(script)
            .iter()
            .map(|r| {
                let lines = match r.lines {
                    None => "?".to_string(),
                    Some(Lines { start, end: None }) => format!("{start}-$"),
                    Some(Lines {
                        start,
                        end: Some(end),
                    }) => format!("{start}-{end}"),
                };
                let path = join(r.dir.as_deref(), &r.path);
                format!("{} {path} {lines}", r.reader)
            })
            .collect()
    }

    #[test]
    fn plain_readers() {
        assert_eq!(reads("cat src/a.rs"), ["cat src/a.rs 1-$"]);
        assert_eq!(reads("cat -n a b"), ["cat a 1-$", "cat b 1-$"]);
        assert_eq!(reads("sed -n '10,40p' src/a.rs"), ["sed src/a.rs 10-40"]);
        assert_eq!(reads("sed -n 7p a"), ["sed a 7-7"]);
        assert_eq!(reads("sed -n '5,$p' a"), ["sed a 5-$"]);
        assert_eq!(reads("sed -n '5,+3p' a"), ["sed a 5-8"]);
        assert_eq!(
            reads("sed -n -e '1,3p' -e '9,12p' a"),
            ["sed a 1-3", "sed a 9-12"]
        );
        assert_eq!(
            reads("sed -n '1,20p;40,60p' a"),
            ["sed a 1-20", "sed a 40-60"]
        );
        assert_eq!(reads("sed -n '10,20p;20q' a"), ["sed a 10-20"]);
        assert_eq!(reads("sed -n '10,200p;50q' a"), ["sed a 10-50"]);
        assert_eq!(reads("head -n 20 a"), ["head a 1-20"]);
        assert_eq!(reads("head -20 a b"), ["head a 1-20", "head b 1-20"]);
        assert_eq!(reads("head a"), ["head a 1-10"]);
        assert_eq!(reads("head --lines=5 a"), ["head a 1-5"]);
        assert_eq!(reads("tail -n +30 a"), ["tail a 30-$"]);
        assert_eq!(reads("tail +30 a"), ["tail a 30-$"]);
        assert_eq!(reads("nl -ba a"), ["nl a 1-$"]);
        assert_eq!(reads("nl -b a -w 4 a.rs"), ["nl a.rs 1-$"]);
    }

    #[test]
    fn lines_the_command_does_not_say() {
        assert_eq!(reads("tail -n 20 a"), ["tail a ?"]);
        assert_eq!(reads("tail -5 a"), ["tail a ?"]);
        assert_eq!(reads("tail a"), ["tail a ?"]);
        assert_eq!(reads("head -c 200 a"), ["head a ?"]);
        assert_eq!(reads("head -n -5 a"), ["head a ?"]);
        // line numbers run on across files
        assert_eq!(reads("sed -n '1,5p' a b"), ["sed a ?", "sed b ?"]);
        assert_eq!(reads("sed -sn '1,5p' a b"), ["sed a 1-5", "sed b 1-5"]);
        // a filter over several files or ranges
        assert_eq!(reads("cat a b | head -5"), ["cat a ?", "cat b ?"]);
        assert_eq!(reads("sed -n '1,9p;20,29p' a | head -12"), ["sed a ?"]);
        assert_eq!(reads("cat a | head -c 100"), ["cat a ?"]);
        assert_eq!(reads("cat a | tail -3"), ["cat a ?"]);
    }

    #[test]
    fn pipelines_narrow_the_lines() {
        assert_eq!(reads("nl -ba a | sed -n '10,40p'"), ["nl a 10-40"]);
        assert_eq!(reads("cat a | head -50"), ["cat a 1-50"]);
        assert_eq!(
            reads("cat -n a | sed -n '3,4p;8p'"),
            ["cat a 3-4", "cat a 8-8"]
        );
        assert_eq!(reads("sed -n '100,200p' a | head -20"), ["sed a 100-119"]);
        assert_eq!(reads("sed -n '100,200p' a | tail -20"), ["sed a 181-200"]);
        assert_eq!(
            reads("sed -n '100,200p' a | tail -n +11"),
            ["sed a 110-200"]
        );
        assert_eq!(
            reads("sed -n '100,200p' a | sed -n '2,3p'"),
            ["sed a 101-102"]
        );
        assert_eq!(reads("head -100 a | tail -10"), ["head a 91-100"]);
        assert_eq!(
            reads("nl -ba a | sed -n '10,40p' | cut -c1-160"),
            ["nl a 10-40"]
        );
        assert_eq!(reads("cat a | head -50 | head -5"), ["cat a 1-5"]);
        assert_eq!(reads("cat a 2>/dev/null | head -5"), ["cat a 1-5"]);
        // nothing of the lines is left
        assert_eq!(reads("sed -n '100,200p' a | sed -n '500,600p'"), [""; 0]);
    }

    #[test]
    fn what_is_not_a_read() {
        for script in [
            "cat",
            "cat -",
            "cat a > b",
            "cat a >> b",
            "cat a &> b",
            "sed -n '1,5p' < a",
            "cat a | grep fn",
            "cat a | wc -l",
            "sed 's/a/b/' a",
            "sed -i 's/a/b/' a",
            "sed -n '/fn /p' a",
            "sed -n '1,5p;2q;9p' a",
            "sed -n '0,5p' a",
            "tail -f a",
            "head -0 a",
            "cat $FILE",
            "cat \"$DIR/a\"",
            "cat src/*.rs",
            "cat ~/a",
            "cat a{1,2}",
            "FOO=1 cat a",
            "sudo cat a",
            "echo \"cat a\"",
            "echo cat a",
            "git show HEAD:a | sed -n '1,5p'",
            "for f in a b; do cat $f; done",
            "if true; then cat a; fi",
            "echo $(cat a)",
            "(cd x && cat a)",
            "cat 'unclosed",
            "ls | cat a",
            "cat a | sed -n '1,5p' b",
        ] {
            assert_eq!(reads(script), [""; 0], "{script}");
        }
    }

    #[test]
    fn command_lines() {
        assert_eq!(
            reads("cd src && sed -n '1,5p' a.rs; cat ../b"),
            ["sed src/a.rs 1-5", "cat b 1-$"]
        );
        assert_eq!(reads("cd /x/y && cd ../z && cat a"), ["cat /x/z/a 1-$"]);
        assert_eq!(
            reads("cat a\nsed -n '1,2p' b || true\ncat c &"),
            ["cat a 1-$", "sed b 1-2", "cat c 1-$"]
        );
        assert_eq!(
            reads("cat \"my file\" 'b c' d\\ e"),
            ["cat my file 1-$", "cat b c 1-$", "cat d e 1-$"]
        );
        assert_eq!(reads("cat a 2>&1"), ["cat a 1-$"]);
        assert_eq!(reads("cat a # then > b"), ["cat a 1-$"]);
        assert_eq!(reads("cat -- -n"), ["cat -n 1-$"]);
        // where this reading stops: what came before still counts
        assert_eq!(reads("cat a; cd - ; cat b"), ["cat a 1-$"]);
        assert_eq!(reads("cat a; cd $HOME; cat b"), ["cat a 1-$"]);
        assert_eq!(reads("cat a; x=$(cat b); cat c"), ["cat a 1-$"]);
        assert_eq!(
            reads("cat a; echo `cat b; cat c; cat d`; cat e"),
            ["cat a 1-$"]
        );
        assert_eq!(reads("cat a; echo 'cat b\ncat c"), ["cat a 1-$"]);
        // text that looks like commands: a message with an odd quote in a
        // substitution inside quotes
        let message = "cat a; git commit -m \"$(cat <<'EOF'\n5\" pipe; cat x\nEOF\n)\"; cat b";
        assert_eq!(reads(message), ["cat a 1-$"]);
    }

    #[test]
    fn here_documents_are_not_commands() {
        let script = "cat a; cat > b <<'EOF'\ncat c\nit's\nEOF\ncat d";
        assert_eq!(reads(script), ["cat a 1-$", "cat d 1-$"]);
        // two documents on one line, the second with its tabs stripped
        let script = "cat a - <<ONE; cat <<-\"TWO\" > f\ncat b\nONE\n\tcat c\n\tTWO\ncat d";
        assert_eq!(reads(script), ["cat d 1-$"]);
        // no closing line: the rest is the document
        assert_eq!(reads("cat a\npython3 - <<PY\ncat b\ncat c"), ["cat a 1-$"]);
        // a here-string is input too
        assert_eq!(
            reads("cat a; sed -n 1p <<< 'cat b'; cat c"),
            ["cat a 1-$", "cat c 1-$"]
        );
        assert_eq!(reads("cat a <<EOF\nx\nEOF"), [""; 0]);
    }

    #[test]
    fn paths_resolve_by_name() {
        assert_eq!(join(Some("/x/y"), "a/./b"), "/x/y/a/b");
        assert_eq!(join(Some("/x/y"), "../a"), "/x/a");
        assert_eq!(join(Some("/x/y"), "/a/b/../c"), "/a/c");
        assert_eq!(join(Some("/x"), "../../a"), "/a");
        assert_eq!(join(None, "a/../../b"), "../b");
        assert_eq!(join(None, "./a//b/"), "a/b");
        assert_eq!(join(None, "."), ".");
        assert_eq!(join(Some("x"), "../y/a"), "y/a");
    }

    #[test]
    fn what_a_read_returned() {
        let json = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        let got = |input: &str, stated: Option<&str>, text: &str, image: bool| {
            let stated = stated.map(json);
            let r = read_returned(Some(&json(input)), stated.as_ref(), text, image);
            let lines = r.lines.map(|l| (l.start, l.end));
            assert_eq!(r.whole_file, !input.contains("offset"), "{input}");
            (r.kind, lines, r.file_lines, r.lines_from)
        };
        let file = r#"{"file_path":"/x/a"}"#;
        let part = r#"{"file_path":"/x/a","offset":40,"limit":20}"#;
        // the tool's own record
        let stated = r#"{"type":"text","file":{"filePath":"/x/a","content":"","numLines":12,"startLine":40,"totalLines":51}}"#;
        assert_eq!(
            got(part, Some(stated), "", false),
            (
                "text".into(),
                Some((40, Some(51))),
                Some(51),
                Some("result")
            )
        );
        let empty = r#"{"type":"text","file":{"numLines":0,"startLine":1,"totalLines":0}}"#;
        assert_eq!(
            got(file, Some(empty), "", false),
            ("text".into(), None, Some(0), Some("result"))
        );
        // an unchanged file returns nothing of the lines asked for
        let unchanged = r#"{"type":"file_unchanged","file":{"filePath":"/x/a"}}"#;
        assert_eq!(
            got(part, Some(unchanged), "", false),
            (
                "unchanged".into(),
                Some((40, Some(59))),
                None,
                Some("input")
            )
        );
        let image = r#"{"type":"image","file":{"base64":""}}"#;
        assert_eq!(
            got(file, Some(image), "", false),
            ("image".into(), None, None, None)
        );
        // no record (a subagent transcript): the numbers the text carries
        assert_eq!(
            got(
                part,
                None,
                "40\tfn a() {\n41\t}\n42\t\n\n<system-reminder>x</system-reminder>",
                false
            ),
            ("text".into(), Some((40, Some(42))), None, Some("numbered"))
        );
        assert_eq!(
            got(file, None, "     1\ta\n     2\tb", false),
            ("text".into(), Some((1, Some(2))), None, Some("numbered"))
        );
        assert_eq!(
            got(file, None, "", true),
            ("image".into(), None, None, None)
        );
        assert_eq!(
            got(
                file,
                None,
                "Wasted call — file unchanged since your last Read. Refer to that earlier tool_result instead.",
                false
            ),
            ("unchanged".into(), Some((1, None)), None, Some("input"))
        );
        // a text without numbers, an error's string record
        assert_eq!(
            got(
                part,
                Some(r#""Error: gone""#),
                "<system-reminder>empty</system-reminder>",
                false
            ),
            ("text".into(), Some((40, Some(59))), None, Some("input"))
        );
    }
}
