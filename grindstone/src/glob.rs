//! Path glob matching for transcript discovery (`--glob <PATTERN>`).
//!
//! Matches `/`-separated paths relative to a scan root without external crate
//! dependencies. Supports:
//!
//! - `*`: zero or more non-`/` characters within one path segment
//! - `?`: one non-`/` character within one path segment
//! - `[abc]`, `[a-z]`, `[!a-z]`, `[^a-z]`: character classes within one segment
//! - `**`: zero or more path segments (must appear as a whole path segment)
//!
//! Patterns are validated fail-closed: empty patterns, NUL bytes, leading `/`
//! (absolute paths), `..` traversal segments, and unclosed character classes
//! return [`GlobError`].

use std::fmt;

/// Why a glob pattern was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobError {
    pub pattern: String,
    pub message: String,
}

impl fmt::Display for GlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid glob pattern {:?}: {}",
            self.pattern, self.message
        )
    }
}

impl std::error::Error for GlobError {}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Segment {
    /// `**` — matches zero or more path segments.
    GlobStar,
    /// Pattern matching a single path segment (no `/`).
    Tokens(Vec<Token>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Star,
    AnyChar,
    Literal(char),
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ClassItem {
    Single(char),
    Range(char, char),
}

/// One validated relative path glob pattern.
#[derive(Clone, Debug)]
pub struct GlobPattern {
    raw: String,
    segments: Vec<Segment>,
}

/// A set of validated glob patterns (matches if ANY pattern matches).
#[derive(Clone, Debug, Default)]
pub struct GlobSet {
    patterns: Vec<GlobPattern>,
}

impl GlobPattern {
    pub fn parse(pattern: &str) -> Result<Self, GlobError> {
        let err = |msg: &str| GlobError {
            pattern: pattern.to_string(),
            message: msg.to_string(),
        };

        if pattern.is_empty() {
            return Err(err("pattern cannot be empty"));
        }
        if pattern.contains('\0') {
            return Err(err("pattern cannot contain NUL bytes"));
        }
        if pattern.starts_with('/') || pattern.starts_with('\\') {
            return Err(err("pattern must be relative to --root (no leading '/')"));
        }

        // Normalize `./` leading prefix only if harmless; reject `..` everywhere.
        let mut segments = Vec::new();
        for seg in pattern.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                return Err(err("pattern cannot contain '..' traversal segments"));
            }
            if seg == "**" {
                // Collapse consecutive `**` segments so matching stays O(n*m).
                if !matches!(segments.last(), Some(Segment::GlobStar)) {
                    segments.push(Segment::GlobStar);
                }
            } else {
                segments.push(Segment::Tokens(parse_segment_tokens(seg, pattern)?));
            }
        }

        if segments.is_empty() {
            return Err(err("pattern contains no path segments"));
        }

        Ok(Self {
            raw: pattern.to_string(),
            segments,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// True if `rel_path` (normalized `/`-separated path relative to root) matches.
    pub fn is_match(&self, rel_path: &str) -> bool {
        if rel_path.is_empty() || rel_path.starts_with('/') {
            return false;
        }
        let path_segs: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
        if path_segs.is_empty() {
            return false;
        }
        match_segments(&self.segments, &path_segs)
    }

    /// Conservative directory-pruning check: returns `true` if ANY file inside
    /// `rel_dir` (a directory relative to root, `""` for root itself) *could*
    /// match this pattern. Never returns a false negative.
    pub fn may_enter_dir(&self, rel_dir: &str) -> bool {
        if rel_dir.is_empty() {
            return true;
        }
        let dir_segs: Vec<&str> = rel_dir.split('/').filter(|s| !s.is_empty()).collect();
        if dir_segs.is_empty() {
            return true;
        }
        prefix_could_match(&self.segments, &dir_segs)
    }
}

impl GlobSet {
    pub fn new<S: AsRef<str>>(patterns: &[S]) -> Result<Self, GlobError> {
        let mut parsed = Vec::with_capacity(patterns.len());
        for p in patterns {
            parsed.push(GlobPattern::parse(p.as_ref())?);
        }
        Ok(Self { patterns: parsed })
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn is_match(&self, rel_path: &str) -> bool {
        self.patterns.iter().any(|p| p.is_match(rel_path))
    }

    pub fn may_enter_dir(&self, rel_dir: &str) -> bool {
        if self.patterns.is_empty() {
            return true;
        }
        self.patterns.iter().any(|p| p.may_enter_dir(rel_dir))
    }

    pub fn patterns(&self) -> &[GlobPattern] {
        &self.patterns
    }
}

fn parse_segment_tokens(seg: &str, full_pattern: &str) -> Result<Vec<Token>, GlobError> {
    let err = |msg: &str| GlobError {
        pattern: full_pattern.to_string(),
        message: msg.to_string(),
    };
    let chars: Vec<char> = seg.chars().collect();
    let mut i = 0;
    let mut tokens = Vec::new();
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if !matches!(tokens.last(), Some(Token::Star)) {
                    tokens.push(Token::Star);
                }
                i += 1;
            }
            '?' => {
                tokens.push(Token::AnyChar);
                i += 1;
            }
            '\\' => {
                i += 1;
                if i >= chars.len() {
                    return Err(err("trailing backslash escape in segment"));
                }
                tokens.push(Token::Literal(chars[i]));
                i += 1;
            }
            '[' => {
                i += 1;
                if i >= chars.len() {
                    return Err(err("unclosed character class '['"));
                }
                let negated = if chars[i] == '!' || chars[i] == '^' {
                    i += 1;
                    true
                } else {
                    false
                };
                let mut items = Vec::new();
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == ']' && !items.is_empty() {
                        closed = true;
                        i += 1;
                        break;
                    }
                    let c = chars[i];
                    if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i + 2] != ']' {
                        let end = chars[i + 2];
                        if c > end {
                            return Err(err("inverted character range in '[...]'"));
                        }
                        items.push(ClassItem::Range(c, end));
                        i += 3;
                    } else {
                        items.push(ClassItem::Single(c));
                        i += 1;
                    }
                }
                if !closed {
                    return Err(err("unclosed character class '['"));
                }
                tokens.push(Token::Class { negated, items });
            }
            c => {
                tokens.push(Token::Literal(c));
                i += 1;
            }
        }
    }
    Ok(tokens)
}

fn match_tokens(tokens: &[Token], text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let m = tokens.len();
    let n = chars.len();
    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for tok in tokens {
        let mut next = vec![false; n + 1];
        match tok {
            Token::Star => {
                let mut seen = false;
                for j in 0..=n {
                    if dp[j] {
                        seen = true;
                    }
                    next[j] = seen;
                }
            }
            Token::AnyChar => {
                if n > 0 {
                    next[1..=n].copy_from_slice(&dp[..n]);
                }
            }
            Token::Literal(c) => {
                for j in 1..=n {
                    next[j] = dp[j - 1] && chars[j - 1] == *c;
                }
            }
            Token::Class { negated, items } => {
                for j in 1..=n {
                    if !dp[j - 1] {
                        continue;
                    }
                    let ch = chars[j - 1];
                    let in_set = items.iter().any(|it| match *it {
                        ClassItem::Single(x) => ch == x,
                        ClassItem::Range(lo, hi) => ch >= lo && ch <= hi,
                    });
                    next[j] = if *negated { !in_set } else { in_set };
                }
            }
        }
        dp = next;
    }
    let _ = m;
    dp[n]
}

fn match_segments(pat: &[Segment], path: &[&str]) -> bool {
    let n = path.len();
    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for seg in pat {
        let mut next = vec![false; n + 1];
        match seg {
            Segment::GlobStar => {
                let mut seen = false;
                for j in 0..=n {
                    if dp[j] {
                        seen = true;
                    }
                    next[j] = seen;
                }
            }
            Segment::Tokens(toks) => {
                for j in 1..=n {
                    if dp[j - 1] && match_tokens(toks, path[j - 1]) {
                        next[j] = true;
                    }
                }
            }
        }
        dp = next;
    }
    dp[n]
}

/// True if there exists at least one non-empty suffix `rest` (1+ segments)
/// such that `dir ++ rest` matches `pat`.
fn prefix_could_match(pat: &[Segment], dir: &[&str]) -> bool {
    // Track which pattern indices `i` can be reached after consuming `dir[..j]`.
    let m = pat.len();
    let mut reach = vec![false; m + 1];
    reach[0] = true;
    // Propagate zero-segment GlobStar at index 0
    for i in 0..m {
        if reach[i] && matches!(pat[i], Segment::GlobStar) {
            reach[i + 1] = true;
        }
    }

    for &dseg in dir {
        let mut next = vec![false; m + 1];
        for i in 0..m {
            if !reach[i] {
                continue;
            }
            match &pat[i] {
                Segment::GlobStar => {
                    // GlobStar can consume `dseg` and stay at `i` (or finish into `i + 1`)
                    next[i] = true;
                    next[i + 1] = true;
                }
                Segment::Tokens(toks) => {
                    if match_tokens(toks, dseg) {
                        next[i + 1] = true;
                    }
                }
            }
        }
        // Zero-segment GlobStar propagation
        for i in 0..m {
            if next[i] && matches!(pat[i], Segment::GlobStar) {
                next[i + 1] = true;
            }
        }
        reach = next;
    }

    // After matching all segments of `dir`, we need at least one more file segment
    // to be consumable by the remaining pattern `pat[i..]`.
    for (i, &ok) in reach.iter().enumerate() {
        if !ok {
            continue;
        }
        if i < m {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_single_and_recursive_globs() {
        let p = GlobPattern::parse("*/sessions/*/runs/*/arms/*/events.jsonl").unwrap();
        assert!(p.is_match("audit-Netflix-atlas/sessions/hunt-4d3c/runs/1/arms/agent/events.jsonl"));
        assert!(!p.is_match("audit-Netflix-atlas/sessions/hunt-4d3c/burst.json"));
        assert!(p.may_enter_dir("audit-Netflix-atlas"));
        assert!(p.may_enter_dir("audit-Netflix-atlas/sessions"));
        assert!(!p.may_enter_dir("audit-Netflix-atlas/baseline"));
        assert!(!p.may_enter_dir("audit-Netflix-atlas/sessions/hunt-4d3c/runs/1/arms/agent/extra"));

        let rec = GlobPattern::parse("**/arms/[a-z]*/events.jsonl*").unwrap();
        assert!(rec.is_match("a/b/c/arms/agent/events.jsonl"));
        assert!(rec.is_match("arms/agent/events.jsonl.zst"));
        assert!(!rec.is_match("a/b/arms/123/events.jsonl"));
        assert!(rec.may_enter_dir("anything/deep"));

        let q = GlobPattern::parse("run-?/ev[!0-9].jsonl").unwrap();
        assert!(q.is_match("run-1/eva.jsonl"));
        assert!(!q.is_match("run-10/eva.jsonl"));
        assert!(!q.is_match("run-1/ev9.jsonl"));
    }

    #[test]
    fn rejects_invalid_and_traversal_patterns() {
        for bad in [
            "",
            "/abs/path/*.jsonl",
            "../escape/*.jsonl",
            "foo/../bar.jsonl",
            "unclosed/[abc.jsonl",
            "bad-range/[z-a].jsonl",
            "trailing\\",
            "nul\0byte.jsonl",
        ] {
            assert!(
                GlobPattern::parse(bad).is_err(),
                "expected pattern {bad:?} to be rejected"
            );
        }
    }
}
