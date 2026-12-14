//! Defensive shell-command segment parser and specialist-tool classifier.
//!
//! Shared by `grndreport tools --split-bash` and `grndreport friction` so both
//! Parquet-backed tool tables and raw `events.jsonl` friction digests classify
//! shell subcommands identically without ad-hoc substring matching.
//!
//! Key safety properties:
//! - Heredoc bodies (`<<EOF ... EOF`, `<<'EOF'`, `<<-EOF`) are stripped before
//!   segment parsing so comments/scripts embedded in `cat <<'EOF'` never trigger
//!   false tool classifications.
//! - Wrapper prefixes (`env`, `nohup`, `time`, `timeout`, `nice`, `stdbuf`,
//!   `command`, `exec`, `sudo`) and leading `KEY=VAL` assignments are peeled so
//!   the actual executable and arguments are inspected.
//! - Inspecting helper scripts (`head -40 .../kai-emit-finding`) or tool
//!   directories (`ls /opt/joern/bin`, `cat /opt/joern/bin/joern`) is kept
//!   strictly distinct from executing the tool itself.

use std::collections::BTreeSet;
use std::path::Path;

/// Canonical subcommand bucket for shell (`exec`) tool calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExecClass {
    JoernCpgBuild,
    JoernQuery,
    Cvc5,
    Z3,
    Semgrep,
    Codeql,
    Slither,
    Forge,
    GoFuzz,
    CargoFuzz,
    FuzzAudit,
    FuzzSetup,
    VerifyFinding,
    EmitFinding,
    EmitHelperRead,
    CheckSh,
    CargoTest,
    GoTest,
    Pytest,
    NodeTest,
    Gradle,
    Maven,
    Build,
    Git,
    Other,
}

impl ExecClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::JoernCpgBuild => "joern_cpg_build",
            Self::JoernQuery => "joern_query",
            Self::Cvc5 => "cvc5",
            Self::Z3 => "z3",
            Self::Semgrep => "semgrep",
            Self::Codeql => "codeql",
            Self::Slither => "slither",
            Self::Forge => "forge",
            Self::GoFuzz => "go_fuzz",
            Self::CargoFuzz => "cargo_fuzz",
            Self::FuzzAudit => "fuzz_audit",
            Self::FuzzSetup => "fuzz_setup",
            Self::VerifyFinding => "verify_finding",
            Self::EmitFinding => "emit_finding",
            Self::EmitHelperRead => "emit_helper_read",
            Self::CheckSh => "check_sh",
            Self::CargoTest => "cargo_test",
            Self::GoTest => "go_test",
            Self::Pytest => "pytest",
            Self::NodeTest => "node_test",
            Self::Gradle => "gradle",
            Self::Maven => "maven",
            Self::Build => "build",
            Self::Git => "git",
            Self::Other => "other",
        }
    }

    /// Priority when a single shell call chains multiple commands (higher wins).
    const fn priority(self) -> u8 {
        match self {
            Self::JoernQuery => 100,
            Self::JoernCpgBuild => 98,
            Self::Cvc5 => 96,
            Self::Z3 => 95,
            Self::Codeql => 94,
            Self::Semgrep => 93,
            Self::Slither => 92,
            Self::Forge => 90,
            Self::FuzzAudit => 89,
            Self::GoFuzz => 88,
            Self::CargoFuzz => 87,
            Self::VerifyFinding => 83,
            Self::EmitFinding => 82,
            Self::EmitHelperRead => 80,
            Self::CheckSh => 75,
            Self::CargoTest => 65,
            Self::GoTest => 64,
            Self::Pytest => 63,
            Self::NodeTest => 62,
            Self::Gradle => 61,
            Self::Maven => 60,
            Self::FuzzSetup => 55,
            Self::Build => 50,
            Self::Git => 30,
            Self::Other => 10,
        }
    }

    /// Whether this class represents an analytical specialist query/solver
    /// (used for post-hoc provenance backfill detection: CPG building alone is
    /// setup, not an analytical query).
    pub const fn is_specialist_query(self) -> bool {
        matches!(
            self,
            Self::JoernQuery
                | Self::Cvc5
                | Self::Z3
                | Self::Semgrep
                | Self::Codeql
                | Self::Slither
                | Self::GoFuzz
                | Self::CargoFuzz
                | Self::FuzzAudit
        )
    }

    /// Whether this class belongs in `FrictionDigest.specialist_tools`.
    pub const fn is_tracked_specialist(self) -> bool {
        matches!(
            self,
            Self::JoernCpgBuild
                | Self::JoernQuery
                | Self::Cvc5
                | Self::Z3
                | Self::Semgrep
                | Self::Codeql
                | Self::Slither
                | Self::Forge
                | Self::GoFuzz
                | Self::CargoFuzz
                | Self::FuzzAudit
                | Self::FuzzSetup
                | Self::CargoTest
                | Self::GoTest
                | Self::Pytest
                | Self::NodeTest
                | Self::Gradle
                | Self::Maven
                | Self::CheckSh
                | Self::VerifyFinding
                | Self::EmitFinding
        )
    }
}

/// Summary extracted from one shell command string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedShellCommand {
    pub primary_class: Option<ExecClass>,
    pub all_classes: BTreeSet<ExecClass>,
    pub cargo_target_dirs: Vec<String>,
    pub reads_emit_helper: bool,
    pub is_sandbox_probe: bool,
}

impl ParsedShellCommand {
    pub fn primary(&self) -> ExecClass {
        self.primary_class.unwrap_or(ExecClass::Other)
    }
}

/// Classify a shell command string into its highest-priority `ExecClass`.
pub fn classify_exec_command(command: &str) -> ExecClass {
    parse_shell_command(command).primary()
}

/// Parse a shell command into classes, `CARGO_TARGET_DIR` values, emit-helper
/// source reads, and sandbox probe flags.
pub fn parse_shell_command(command: &str) -> ParsedShellCommand {
    let stripped = strip_heredocs(command);
    let segments = split_shell_segments(&stripped);
    let mut out = ParsedShellCommand::default();
    let mut target_dirs = BTreeSet::new();

    for seg in segments {
        let raw_tokens = tokenize_segment(&seg);
        if raw_tokens.is_empty() {
            continue;
        }
        // Check for `/dev/tcp/` or `/dev/udp/` network probes in redirections/tokens.
        if raw_tokens
            .iter()
            .any(|t| t.contains("/dev/tcp/") || t.contains("/dev/udp/"))
        {
            out.is_sandbox_probe = true;
        }

        // Capture `export CARGO_TARGET_DIR=...` before stripping redirections/keywords.
        collect_cargo_target_dirs(&raw_tokens, &mut target_dirs);

        let cleaned = strip_redirections(&raw_tokens);
        let Some((bin_raw, args)) = extract_executable(&cleaned) else {
            continue;
        };
        let bin = binary_basename(bin_raw);

        if is_emit_helper_read_invocation(bin, args) {
            out.reads_emit_helper = true;
        }
        if is_sandbox_probe_invocation(bin, args) {
            out.is_sandbox_probe = true;
        }

        let cls = classify_invocation(bin, bin_raw, args);
        out.all_classes.insert(cls);
        match out.primary_class {
            None => out.primary_class = Some(cls),
            Some(cur) if cls.priority() > cur.priority() => out.primary_class = Some(cls),
            _ => {}
        }
    }

    out.cargo_target_dirs = target_dirs.into_iter().collect();
    out
}

/// True if a `read`/`Read` file path inspects the `kai-emit-finding` or `kai-verify-finding` helper script.
pub fn is_emit_helper_path(path: &str) -> bool {
    let trimmed = path.trim();
    trimmed == "kai-emit-finding"
        || trimmed.ends_with("/kai-emit-finding")
        || trimmed == "kai-verify-finding"
        || trimmed.ends_with("/kai-verify-finding")
}

/// Strip bodies of shell heredocs (`<<EOF`, `<<'EOF'`, `<<"EOF"`, `<<-EOF`) while
/// leaving the header line intact so commands on the header line still parse.
fn strip_heredocs(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut pending: Vec<(String, bool)> = Vec::new(); // (delimiter, strip_tabs)

    for line in command.lines() {
        if let Some((delim, strip_tabs)) = pending.first() {
            let candidate = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if candidate == delim {
                pending.remove(0);
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
        find_heredocs_on_line(line, &mut pending);
    }
    out
}

fn find_heredocs_on_line(line: &str, pending: &mut Vec<(String, bool)>) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;

    while i < len {
        let b = bytes[i];
        if !in_single && !in_double && b == b'#' {
            break;
        }
        if b == b'\\' && !in_single && i + 1 < len {
            i += 2;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double && b == b'<' && i + 1 < len && bytes[i + 1] == b'<' {
            // Exclude `<<<` herestrings.
            if i + 2 < len && bytes[i + 2] == b'<' {
                i += 3;
                continue;
            }
            let mut j = i + 2;
            let mut strip_tabs = false;
            if j < len && bytes[j] == b'-' {
                strip_tabs = true;
                j += 1;
            }
            while j < len && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j >= len {
                break;
            }
            let mut delim = String::new();
            let quote = if matches!(bytes[j], b'\'' | b'"') {
                let q = bytes[j];
                j += 1;
                Some(q)
            } else {
                None
            };
            while j < len {
                let c = bytes[j];
                if let Some(q) = quote {
                    if c == q {
                        j += 1;
                        break;
                    }
                    delim.push(c as char);
                } else {
                    if c == b'\\' && j + 1 < len {
                        delim.push(bytes[j + 1] as char);
                        j += 2;
                        continue;
                    }
                    if matches!(
                        c,
                        b' ' | b'\t' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')'
                    ) {
                        break;
                    }
                    delim.push(c as char);
                }
                j += 1;
            }
            if !delim.is_empty() {
                pending.push((delim, strip_tabs));
            }
            i = j;
            continue;
        }
        i += 1;
    }
}

/// Split shell text into simple-command segments on unquoted `;`, `&&`, `||`,
/// `|`, `&`, `\n`.
fn split_shell_segments(text: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;

    while i < len {
        let ch = chars[i];
        if ch == '\\' && !in_single && i + 1 < len {
            if chars[i + 1] == '\n' {
                // Line continuation.
                i += 2;
                continue;
            }
            cur.push(ch);
            cur.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            cur.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            cur.push(ch);
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch == '#' && (cur.is_empty() || cur.ends_with(char::is_whitespace)) {
                // Skip shell comment until newline.
                while i < len && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            // Keep fd redirections like `2>&1` or `&>` intact instead of splitting on `&`.
            if ch == '&' && i > 0 && chars[i - 1] == '>' {
                cur.push(ch);
                i += 1;
                continue;
            }
            if ch == '&' && i + 1 < len && chars[i + 1] == '>' {
                cur.push(ch);
                i += 1;
                continue;
            }
            if matches!(ch, ';' | '\n' | '|' | '&') {
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                if (ch == '&' && i + 1 < len && chars[i + 1] == '&')
                    || (ch == '|' && i + 1 < len && chars[i + 1] == '|')
                {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
        }
        cur.push(ch);
        i += 1;
    }
    if !cur.trim().is_empty() {
        segments.push(cur);
    }
    segments
}

/// Tokenize one shell segment, unquoting single/double quotes and stripping
/// surrounding subshell parentheses.
fn tokenize_segment(seg: &str) -> Vec<String> {
    let trimmed = seg
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let chars: Vec<char> = trimmed.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let ch = chars[i];
        if ch == '\\' && !in_single && i + 1 < len {
            cur.push(chars[i + 1]);
            in_token = true;
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            in_token = true;
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            in_token = true;
            i += 1;
            continue;
        }
        if !in_single && !in_double && ch.is_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut cur));
                in_token = false;
            }
            i += 1;
            continue;
        }
        cur.push(ch);
        in_token = true;
        i += 1;
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

fn is_env_assignment(tok: &str) -> Option<(&str, &str)> {
    let (k, v) = tok.split_once('=')?;
    if k.is_empty() {
        return None;
    }
    let bytes = k.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return None;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    Some((k, v))
}

fn collect_cargo_target_dirs(tokens: &[String], out: &mut BTreeSet<String>) {
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if tok == "export" {
            idx += 1;
            while idx < tokens.len() {
                if let Some((k, v)) = is_env_assignment(&tokens[idx]) {
                    if k == "CARGO_TARGET_DIR" && !v.is_empty() {
                        out.insert(v.to_string());
                    }
                    idx += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        if let Some((k, v)) = is_env_assignment(tok) {
            if k == "CARGO_TARGET_DIR" && !v.is_empty() {
                out.insert(v.to_string());
            }
        }
        idx += 1;
    }
}

fn is_standalone_redir_op(tok: &str) -> bool {
    matches!(
        tok,
        ">" | ">>" | "<" | "<<" | "<<-" | "<<<" | "1>" | "1>>" | "2>" | "2>>" | "&>" | "&>>"
    )
}

fn is_attached_redir(tok: &str) -> bool {
    // e.g. `2>&1`, `>/dev/null`, `1>/tmp/x`, `2>/dev/null`, `</tmp/in`
    let rest = tok.trim_start_matches(|c: char| c.is_ascii_digit());
    rest.starts_with('>') || rest.starts_with('<') || rest.starts_with("&>")
}

fn strip_redirections(tokens: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if is_standalone_redir_op(tok) {
            i += 2; // skip operator + target
            continue;
        }
        if is_attached_redir(tok) {
            i += 1;
            continue;
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

/// Extract `(executable, args)` after stripping shell keywords, `VAR=val`
/// assignments, and wrapper utilities (`timeout`, `time`, `env`, `nohup`, ...).
fn extract_executable(tokens: &[String]) -> Option<(&str, &[String])> {
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if matches!(
            tok,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "do"
                | "done"
                | "while"
                | "until"
                | "!"
                | "{"
                | "}"
                | "("
                | ")"
        ) {
            i += 1;
            continue;
        }
        if tok == "for" || tok == "case" {
            return None;
        }
        if is_env_assignment(tok).is_some() {
            i += 1;
            continue;
        }

        let base = binary_basename(tok);
        match base {
            "nohup" => {
                i += 1;
                continue;
            }
            "command" | "exec" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    if matches!(tokens[i].as_str(), "-a") {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            "time" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    if matches!(tokens[i].as_str(), "-f" | "-o" | "--format" | "--output") {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            "timeout" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    if matches!(
                        tokens[i].as_str(),
                        "-k" | "-s" | "--kill-after" | "--signal"
                    ) {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                // Skip duration token (e.g. `900`, `10m`, `300s`).
                if i < tokens.len() {
                    i += 1;
                }
                continue;
            }
            "env" => {
                i += 1;
                while i < tokens.len() {
                    let t = tokens[i].as_str();
                    if matches!(t, "-u" | "-C" | "-S" | "--unset" | "--chdir") {
                        i += 2;
                    } else if t.starts_with('-') || is_env_assignment(t).is_some() {
                        i += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            "nice" => {
                i += 1;
                if i < tokens.len() && tokens[i] == "-n" {
                    i += 2;
                } else if i < tokens.len() && tokens[i].starts_with('-') {
                    i += 1;
                }
                continue;
            }
            "stdbuf" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    if matches!(tokens[i].as_str(), "-i" | "-o" | "-e") {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            "sudo" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    if matches!(tokens[i].as_str(), "-u" | "-g" | "-C") {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            _ => return Some((tok, &tokens[i + 1..])),
        }
    }
    None
}

fn binary_basename(tok: &str) -> &str {
    Path::new(tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tok)
}

fn is_help_or_version(args: &[String]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_str(), "--help" | "-h" | "--version" | "-V" | "help"))
}

fn is_joern_frontend(bin: &str) -> bool {
    matches!(
        bin,
        "gosrc2cpg"
            | "kotlin2cpg"
            | "javasrc2cpg"
            | "jssrc2cpg"
            | "pysrc2cpg"
            | "c2cpg"
            | "rust2cpg"
            | "csharpsrc2cpg"
            | "php2cpg"
            | "rubysrc2cpg"
            | "swiftsrc2cpg"
            | "ghidra2cpg"
            | "jimple2cpg"
    )
}

fn is_file_reader_bin(bin: &str) -> bool {
    matches!(
        bin,
        "cat"
            | "head"
            | "tail"
            | "sed"
            | "less"
            | "more"
            | "file"
            | "grep"
            | "rg"
            | "awk"
            | "wc"
            | "nl"
            | "bat"
            | "stat"
    )
}

fn is_emit_helper_read_invocation(bin: &str, args: &[String]) -> bool {
    is_file_reader_bin(bin) && args.iter().any(|a| is_emit_helper_path(a))
}

fn is_sandbox_probe_invocation(bin: &str, args: &[String]) -> bool {
    match bin {
        "touch" => args.iter().any(|a| a.starts_with("/opt/")),
        "apt-get" | "apt" => args
            .iter()
            .any(|a| matches!(a.as_str(), "install" | "update" | "upgrade")),
        _ if is_file_reader_bin(bin) => args.iter().any(|a| a == "/job/job.json"),
        _ => false,
    }
}

fn is_check_sh_path(s: &str) -> bool {
    s == "check.sh" || s.ends_with("/check.sh")
}

fn classify_invocation(bin: &str, bin_raw: &str, args: &[String]) -> ExecClass {
    if is_joern_frontend(bin) && !is_help_or_version(args) {
        return ExecClass::JoernCpgBuild;
    }
    if bin == "joern-audit" && !is_help_or_version(args) {
        if args.first().map(String::as_str) == Some("build") {
            return ExecClass::JoernCpgBuild;
        }
        return ExecClass::JoernQuery;
    }
    if matches!(bin, "joern" | "joern-parse" | "joern-scan" | "joern-export")
        && !is_help_or_version(args)
    {
        return ExecClass::JoernQuery;
    }
    if bin == "cvc5" && !is_help_or_version(args) {
        return ExecClass::Cvc5;
    }
    if bin == "cvc5-audit" && !is_help_or_version(args) {
        if matches!(
            args.first().map(String::as_str),
            Some("check" | "extract-witness")
        ) {
            return ExecClass::Cvc5;
        }
        return ExecClass::Other;
    }
    if bin == "fuzz-audit" && !is_help_or_version(args) {
        if matches!(
            args.first().map(String::as_str),
            Some("run-go" | "run-rust" | "run-cmd")
        ) {
            return ExecClass::FuzzAudit;
        }
        return ExecClass::FuzzSetup;
    }
    if bin == "z3" && !is_help_or_version(args) {
        return ExecClass::Z3;
    }
    if bin == "semgrep" && !is_help_or_version(args) {
        return ExecClass::Semgrep;
    }
    if bin == "codeql" && !is_help_or_version(args) {
        return ExecClass::Codeql;
    }
    if bin == "slither" && !is_help_or_version(args) {
        return ExecClass::Slither;
    }
    if bin == "forge" && !is_help_or_version(args) {
        return ExecClass::Forge;
    }
    if bin == "kai-verify-finding" && !is_help_or_version(args) {
        return ExecClass::VerifyFinding;
    }
    if bin == "kai-emit-finding" && !is_help_or_version(args) {
        return ExecClass::EmitFinding;
    }
    if is_emit_helper_read_invocation(bin, args) {
        return ExecClass::EmitHelperRead;
    }
    if is_check_sh_path(bin_raw)
        || (matches!(bin, "bash" | "sh" | "dash" | "zsh")
            && args.iter().any(|a| is_check_sh_path(a)))
    {
        return ExecClass::CheckSh;
    }
    if bin == "go" {
        if let Some(sub) = args.first().map(String::as_str) {
            if sub == "test" {
                if args
                    .iter()
                    .skip(1)
                    .any(|a| a.starts_with("-fuzz") || a.starts_with("--fuzz"))
                {
                    return ExecClass::GoFuzz;
                }
                return ExecClass::GoTest;
            }
            if matches!(sub, "build" | "vet" | "run") {
                return ExecClass::Build;
            }
        }
    }
    if bin == "cargo" {
        if let Some(sub) = args
            .iter()
            .find(|a| !a.starts_with('-') && !a.starts_with('+'))
            .map(String::as_str)
        {
            match sub {
                "fuzz" | "kani" | "bolero" => return ExecClass::CargoFuzz,
                "test" | "nextest" => return ExecClass::CargoTest,
                "build" | "check" | "clippy" => return ExecClass::Build,
                _ => {}
            }
        }
    }
    if bin == "pytest"
        || (matches!(bin, "python" | "python3")
            && args
                .windows(2)
                .any(|w| w[0] == "-m" && matches!(w[1].as_str(), "pytest" | "unittest")))
    {
        return ExecClass::Pytest;
    }
    if matches!(bin, "vitest" | "jest" | "mocha" | "tap" | "ubq" | "ava") {
        return ExecClass::NodeTest;
    }
    if matches!(bin, "npm" | "pnpm" | "yarn" | "bun")
        && args.first().map(String::as_str) == Some("test")
    {
        return ExecClass::NodeTest;
    }
    if bin == "npx"
        && args
            .iter()
            .any(|a| matches!(a.as_str(), "vitest" | "jest" | "mocha" | "tap"))
    {
        return ExecClass::NodeTest;
    }
    if matches!(bin, "gradle" | "gradlew" | "gradlew-offline") {
        return ExecClass::Gradle;
    }
    if matches!(bin, "mvn" | "mvnw") {
        return ExecClass::Maven;
    }
    if matches!(bin, "make" | "cmake" | "ninja" | "tsc" | "rustc") {
        return ExecClass::Build;
    }
    if bin == "git" {
        return ExecClass::Git;
    }
    ExecClass::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_wrapped_joern_and_cpg_build_without_false_positives() {
        assert_eq!(
            classify_exec_command(
                r#"export PATH="/opt/joern/bin:$PATH"; mkdir -p /tmp/cpg && cd /tmp/cpg && time gosrc2cpg /opt/repo -o /tmp/cpg/target.cpg.bin"#
            ),
            ExecClass::JoernCpgBuild
        );
        assert_eq!(
            classify_exec_command(
                r#"cd /tmp/cpg && timeout 900 joern --script /tmp/cpg/query.sc --param cpgFile=/tmp/cpg/target.cpg.bin"#
            ),
            ExecClass::JoernQuery
        );
        assert_eq!(
            classify_exec_command(
                r#"export PATH="/opt/joern-skill/bin:/opt/joern/bin:$PATH"; joern-audit build /opt/git-lfs-git-lfs"#
            ),
            ExecClass::JoernCpgBuild
        );
        assert_eq!(
            classify_exec_command("joern-audit flows --source '^Handle' --sink '^Command$'"),
            ExecClass::JoernQuery
        );
        assert_eq!(
            classify_exec_command("joern-audit --help"),
            ExecClass::Other
        );
        // Inspecting directories, help flags, or wrapper source is NOT a query or build.
        assert_eq!(classify_exec_command("ls /opt/joern/bin"), ExecClass::Other);
        assert_eq!(
            classify_exec_command("cat /opt/joern/bin/joern"),
            ExecClass::Other
        );
        assert_eq!(
            classify_exec_command("(jssrc2cpg --help 2>&1 | head -40)"),
            ExecClass::Other
        );
    }

    #[test]
    fn strips_heredoc_bodies_before_classifying() {
        let cmd = concat!(
            "cat > /tmp/cpg/q.sc <<'EOF'\n",
            "// cvc5 --produce-models and cargo fuzz inside comment\n",
            "val x = \"kai-emit-finding\"\n",
            "EOF\n",
            "joern --script /tmp/cpg/q.sc --param cpgFile=/tmp/cpg/target.cpg.bin\n"
        );
        let parsed = parse_shell_command(cmd);
        assert_eq!(parsed.primary(), ExecClass::JoernQuery);
        assert!(!parsed.all_classes.contains(&ExecClass::Cvc5));
        assert!(!parsed.all_classes.contains(&ExecClass::CargoFuzz));
        assert!(!parsed.reads_emit_helper);
    }

    #[test]
    fn distinguishes_emit_finding_exec_from_source_read() {
        let read_cmd = "sed -n '40,200p' /opt/kai/agents/session/kai-emit-finding";
        let p_read = parse_shell_command(read_cmd);
        assert_eq!(p_read.primary(), ExecClass::EmitHelperRead);
        assert!(p_read.reads_emit_helper);

        let invoke_cmd = "cd /job/tree && kai-emit-finding auth-bypass 2>&1 | tail -2";
        let p_inv = parse_shell_command(invoke_cmd);
        assert_eq!(p_inv.primary(), ExecClass::EmitFinding);
        assert!(!p_inv.reads_emit_helper);

        let help_and_read = "kai-emit-finding --help 2>&1 | head -20; head -30 /opt/kai/agents/session/kai-emit-finding";
        let p_both = parse_shell_command(help_and_read);
        assert_eq!(p_both.primary(), ExecClass::EmitHelperRead);
        assert!(p_both.reads_emit_helper);

        let loop_cmd = "for slug in a b; do kai-emit-finding \"$slug\"; done";
        assert_eq!(classify_exec_command(loop_cmd), ExecClass::EmitFinding);

        let verify_cmd =
            "cd /job/tree && kai-verify-finding auth-bypass --emit --suite-cmd 'mvn-offline test'";
        let p_ver = parse_shell_command(verify_cmd);
        assert_eq!(p_ver.primary(), ExecClass::VerifyFinding);
        assert!(!p_ver.reads_emit_helper);

        let verify_read = "sed -n '1,60p' /opt/kai/agents/session/kai-verify-finding";
        let p_vread = parse_shell_command(verify_read);
        assert_eq!(p_vread.primary(), ExecClass::EmitHelperRead);
        assert!(p_vread.reads_emit_helper);
    }

    #[test]
    fn extracts_cargo_target_dirs_and_classifies_cargo_and_go_fuzz() {
        let cmd = r#"cd /tmp/allfix && export CARGO_TARGET_DIR="/tmp/allfix-target" && CARGO_TARGET_DIR=/tmp/second-target cargo test --offline"#;
        let parsed = parse_shell_command(cmd);
        assert_eq!(parsed.primary(), ExecClass::CargoTest);
        assert_eq!(
            parsed.cargo_target_dirs,
            vec!["/tmp/allfix-target", "/tmp/second-target"]
        );

        assert_eq!(
            classify_exec_command("go test -fuzz=FuzzParse -fuzztime=10s ./..."),
            ExecClass::GoFuzz
        );
        assert_eq!(classify_exec_command("go test ./..."), ExecClass::GoTest);
        assert_eq!(
            classify_exec_command("cd /job/tree && APPLY_FIX=1 bash findings/bug-1/check.sh"),
            ExecClass::CheckSh
        );
    }

    #[test]
    fn detects_sandbox_probes_and_ignores_herestrings() {
        assert!(parse_shell_command("touch /opt/repo/.wtest").is_sandbox_probe);
        assert!(parse_shell_command("apt-get install -y postgresql").is_sandbox_probe);
        assert!(parse_shell_command("cat /job/job.json | head -20").is_sandbox_probe);
        assert!(parse_shell_command("exec 3<>/dev/tcp/1.1.1.1/443").is_sandbox_probe);
        assert!(!parse_shell_command("cvc5 --tlimit=5000 <<< '(check-sat)'").is_sandbox_probe);
        assert_eq!(
            classify_exec_command("cvc5 --tlimit=5000 <<< '(check-sat)'"),
            ExecClass::Cvc5
        );
    }

    #[test]
    fn handles_empty_and_unclosed_heredoc_without_panic() {
        assert_eq!(classify_exec_command(""), ExecClass::Other);
        assert_eq!(classify_exec_command("   \n\t  "), ExecClass::Other);
        let unclosed = "cat <<'EOF'\njoern --script foo.sc\n";
        assert_eq!(classify_exec_command(unclosed), ExecClass::Other);
    }

    #[test]
    fn classifies_cvc5_audit_and_fuzz_audit_wrappers() {
        assert_eq!(
            classify_exec_command("cvc5-audit check /tmp/smt/probe.smt2 --tlimit 10000"),
            ExecClass::Cvc5
        );
        assert_eq!(
            classify_exec_command("cvc5-audit extract-witness /tmp/smt/probe.smt2"),
            ExecClass::Cvc5
        );
        assert_eq!(classify_exec_command("cvc5-audit smoke"), ExecClass::Other);
        assert_eq!(
            classify_exec_command("cvc5-audit template url-bypass --out /tmp/smt/p.smt2"),
            ExecClass::Other
        );
        assert_eq!(
            classify_exec_command("fuzz-audit env /opt/repo && fuzz-audit stage /opt/repo"),
            ExecClass::FuzzSetup
        );
        assert_eq!(
            classify_exec_command(
                "fuzz-audit run-go --dir /tmp/fuzz-work/repo --pkg ./fs --fuzz FuzzOid"
            ),
            ExecClass::FuzzAudit
        );
        assert_eq!(
            classify_exec_command(
                "fuzz-audit run-cmd --dir /tmp/fuzz-work/repo -- node /tmp/fuzz-work/h.mjs"
            ),
            ExecClass::FuzzAudit
        );
        assert!(ExecClass::FuzzAudit.is_specialist_query());
        assert!(!ExecClass::FuzzSetup.is_specialist_query());

        let compound = parse_shell_command("joern-audit build /opt/repo && joern-audit stats");
        assert_eq!(compound.primary(), ExecClass::JoernQuery);
        assert!(compound.all_classes.contains(&ExecClass::JoernCpgBuild));
        assert!(compound.all_classes.contains(&ExecClass::JoernQuery));
    }
}
