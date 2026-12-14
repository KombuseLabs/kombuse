//! Labels from outside: what only the consumer knows about a session (a
//! study's arm, task and trial, a cohort, an environment), attached to the
//! rows of the `sessions` table so that `cohorts` can group by them.
//!
//! A label file is CSV with a header or JSON. In CSV the first column names
//! what a line matches and the others are label keys:
//!
//! ```text
//! session,arm,task
//! 3f1c0a52-0000-4000-8000-00000000000a,control,t1
//! ```
//!
//! The first column is one of `session` (a session id), `unit` (a
//! transcript's stem: a session id, `agent-<id>`, a Codex thread id),
//! `project` (grindstone's project slug) or `cwd` (a prefix of the session's
//! working directory, matched at a path boundary). An empty cell sets no
//! label. JSON holds the same as `{"session": {"<id>": {"arm": "control"}},
//! "cwd": {...}}`.
//!
//! A row takes the labels of every entry that matches it, the more specific
//! winning key by key: `project`, then `cwd` (shorter prefixes first), then
//! `session`, then `unit`. Several files read as one; a later file wins over
//! an earlier one at the same level.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};

pub type LabelSet = BTreeMap<String, String>;

#[derive(Debug, Clone, Default)]
pub struct Labels {
    pub project: BTreeMap<String, LabelSet>,
    pub cwd: BTreeMap<String, LabelSet>,
    pub session: BTreeMap<String, LabelSet>,
    pub unit: BTreeMap<String, LabelSet>,
}

const LEVELS: [&str; 4] = ["session", "unit", "project", "cwd"];

impl Labels {
    pub fn is_empty(&self) -> bool {
        self.project.is_empty()
            && self.cwd.is_empty()
            && self.session.is_empty()
            && self.unit.is_empty()
    }

    fn level(&mut self, name: &str) -> Result<&mut BTreeMap<String, LabelSet>> {
        Ok(match name {
            "session" => &mut self.session,
            "unit" => &mut self.unit,
            "project" => &mut self.project,
            "cwd" => &mut self.cwd,
            _ => bail!(
                "a label file matches by {}, not {name:?}",
                LEVELS.join(", ")
            ),
        })
    }

    fn add(&mut self, level: &str, key: &str, labels: LabelSet) -> Result<()> {
        let key = if level == "cwd" {
            key.trim_end_matches('/').to_string()
        } else {
            key.to_string()
        };
        if key.is_empty() {
            bail!("a {level} entry with an empty key");
        }
        let at = self.level(level)?.entry(key).or_default();
        at.extend(labels);
        Ok(())
    }

    /// Reads one label file (`.json`, else CSV) and adds it.
    pub fn load(&mut self, path: &Path) -> Result<()> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading labels {}", path.display()))?;
        let r = if path.extension().is_some_and(|e| e == "json") {
            self.add_json(&text)
        } else {
            self.add_csv(&text)
        };
        r.with_context(|| format!("labels {}", path.display()))
    }

    pub fn add_json(&mut self, text: &str) -> Result<()> {
        let v: BTreeMap<String, BTreeMap<String, LabelSet>> =
            serde_json::from_str(text).context("want {level: {key: {label: value}}}")?;
        for (level, entries) in v {
            for (key, labels) in entries {
                self.add(&level, &key, labels)?;
            }
        }
        Ok(())
    }

    pub fn add_csv(&mut self, text: &str) -> Result<()> {
        let mut rows = csv_rows(text)?.into_iter();
        let head = rows.next().ok_or_else(|| anyhow!("empty label file"))?;
        let level = head
            .first()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        self.level(&level)?;
        let keys: Vec<String> = head[1..].iter().map(|k| k.trim().to_string()).collect();
        if keys.iter().any(String::is_empty) {
            bail!("a label column without a name");
        }
        for (i, row) in rows.enumerate() {
            if row.iter().all(|c| c.trim().is_empty()) {
                continue;
            }
            if row.len() != head.len() {
                bail!(
                    "line {}: {} cells, the header has {}",
                    i + 2,
                    row.len(),
                    head.len()
                );
            }
            let labels: LabelSet = keys
                .iter()
                .zip(&row[1..])
                .filter(|(_, v)| !v.is_empty())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            self.add(&level, row[0].trim(), labels)?;
        }
        Ok(())
    }

    /// The labels of a row: its session (`project`, `cwd`, id) and, at grain
    /// `unit`, its transcript.
    pub fn of(
        &self,
        project: &str,
        cwd: Option<&str>,
        session: &str,
        unit: Option<&str>,
    ) -> LabelSet {
        let mut out = LabelSet::new();
        if let Some(l) = self.project.get(project) {
            out.extend(l.clone());
        }
        if let Some(cwd) = cwd {
            let cwd = cwd.trim_end_matches('/');
            // BTreeMap order puts a prefix before its extensions.
            for (prefix, l) in &self.cwd {
                if cwd == prefix
                    || (cwd.starts_with(prefix.as_str())
                        && cwd.as_bytes().get(prefix.len()) == Some(&b'/'))
                {
                    out.extend(l.clone());
                }
            }
        }
        if let Some(l) = self.session.get(session) {
            out.extend(l.clone());
        }
        if let Some(l) = unit.and_then(|u| self.unit.get(u)) {
            out.extend(l.clone());
        }
        out
    }
}

/// RFC 4180 CSV: fields in double quotes may hold commas, quotes (doubled)
/// and line breaks; `\r\n` and `\n` end a record.
fn csv_rows(text: &str) -> Result<Vec<Vec<String>>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (true, '"') if chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            (true, '"') => quoted = false,
            (true, c) => field.push(c),
            (false, '"') if field.is_empty() => quoted = true,
            (false, ',') => row.push(std::mem::take(&mut field)),
            (false, '\r') if chars.peek() == Some(&'\n') => {}
            (false, '\n') => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            (false, c) => field.push(c),
        }
    }
    if quoted {
        bail!("an unterminated quoted field");
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_levels_and_precedence() {
        let mut l = Labels::default();
        l.add_csv("project,team\nalpha,core\n").unwrap();
        l.add_csv("cwd,area\n/src/alpha,app\n/src/alpha/sub/,sub\n")
            .unwrap();
        l.add_csv("session,arm,note\nS1,control,\"a, b \"\"c\"\"\"\nS2,,x\n")
            .unwrap();
        l.add_csv("unit,arm\nagent-1,helper\n").unwrap();
        let get = |p, c, s, u| l.of(p, c, s, u);
        let r = get("alpha", Some("/src/alpha/sub/deep"), "S1", None);
        assert_eq!(r["team"], "core");
        assert_eq!(r["area"], "sub");
        assert_eq!(r["arm"], "control");
        assert_eq!(r["note"], "a, b \"c\"");
        // A unit overrides its session; an empty cell sets nothing.
        assert_eq!(get("alpha", None, "S1", Some("agent-1"))["arm"], "helper");
        assert!(!get("x", None, "S2", None).contains_key("arm"));
        // A prefix matches at a path boundary only.
        assert!(!get("x", Some("/src/alphabet"), "S9", None).contains_key("area"));
        assert!(l.add_csv("host,a\nh,1\n").is_err());
        assert!(l.add_csv("session,a\nS3\n").is_err());
    }

    #[test]
    fn json_form() {
        let mut l = Labels::default();
        l.add_json(r#"{"session": {"S1": {"arm": "x"}}, "cwd": {"/w/": {"env": "lab"}}}"#)
            .unwrap();
        let r = l.of("p", Some("/w/a"), "S1", None);
        assert_eq!((r["arm"].as_str(), r["env"].as_str()), ("x", "lab"));
    }
}
