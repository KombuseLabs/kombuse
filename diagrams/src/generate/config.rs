use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Component, Path};

/// Configuration of source-driven views. Paths are relative to the config root.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema: String,
    pub root: String,
    pub manifests: Vec<String>,
    #[serde(default = "targets")]
    pub targets: Vec<String>,
    pub output_root: String,
    pub views: Vec<View>,
    #[serde(default)]
    pub acknowledge: Vec<Acknowledgement>,
    #[serde(default)]
    pub handwritten: Vec<String>,
    #[serde(default = "max_bytes")]
    pub max_bytes: usize,
    #[serde(default = "max_files")]
    pub max_files: usize,
}
fn targets() -> Vec<String> {
    vec!["lib".into()]
}
fn max_bytes() -> usize {
    64 * 1024 * 1024
}
fn max_files() -> usize {
    4096
}
fn max_nodes() -> usize {
    40
}
fn public() -> String {
    "public".into()
}
fn omit() -> String {
    "omit".into()
}
fn direction() -> String {
    "LR".into()
}
fn normal() -> Vec<String> {
    vec!["normal".into()]
}

/// One bounded structural view. Selections match qualified source identities.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub id: String,
    pub kind: String,
    pub select: Vec<String>,
    #[serde(default = "public")]
    pub visibility: String,
    #[serde(default = "omit")]
    pub external: String,
    #[serde(default = "max_nodes")]
    pub max_nodes: usize,
    pub output: String,
    #[serde(default)]
    pub methods: bool,
    #[serde(default = "direction")]
    pub direction: String,
    #[serde(default = "normal")]
    pub dependencies: Vec<String>,
}

/// Acknowledges exactly one diagnostic, retaining its explanation in output.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Acknowledgement {
    pub code: String,
    pub scope: String,
    pub message: String,
    pub reason: String,
}

pub fn relative(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && Path::new(path)
            .components()
            .all(|p| matches!(p, Component::Normal(_)))
}
pub fn matches(pattern: &str, value: &str) -> bool {
    pattern
        .strip_suffix('*')
        .map_or(pattern == value, |prefix| value.starts_with(prefix))
}
impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != "diagrams-config/1"
            || self.manifests.is_empty()
            || self.views.is_empty()
            || self.targets.is_empty()
            || self.max_bytes == 0
            || self.max_files == 0
        {
            return Err("expected diagrams-config/1 with nonempty manifests, targets, views and positive limits".into());
        }
        if !relative(&self.output_root)
            || self.manifests.iter().any(|s| !relative(s))
            || self.handwritten.iter().any(|s| !relative(s))
        {
            return Err("input/output paths must be normalized relative paths below root".into());
        }
        let mut ids = BTreeSet::new();
        let mut outputs = BTreeSet::new();
        for v in &self.views {
            if v.id.is_empty()
                || !v.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                || !ids.insert(&v.id)
                || !outputs.insert(&v.output)
                || !relative(&v.output)
                || !v.output.ends_with(".md")
            {
                return Err(format!(
                    "invalid/duplicate view identity or Markdown output: {}",
                    v.id
                ));
            }
            if !["LR", "TB"].contains(&v.direction.as_str())
                || !["types", "modules", "packages"].contains(&v.kind.as_str())
                || !["all", "public"].contains(&v.visibility.as_str())
                || !["omit", "boundary"].contains(&v.external.as_str())
                || v.select.is_empty()
                || v.max_nodes == 0
                || v.dependencies
                    .iter()
                    .any(|s| !["normal", "dev", "build"].contains(&s.as_str()))
            {
                return Err(format!("invalid options for view {}", v.id));
            }
            for p in &v.select {
                if p.is_empty() || p.strip_suffix('*').unwrap_or(p).contains('*') {
                    return Err(format!("only a trailing wildcard is supported: {p}"));
                }
            }
        }
        for a in &self.acknowledge {
            if a.reason.trim().is_empty() {
                return Err("a diagnostic acknowledgement needs a reason".into());
            }
        }
        for a in &outputs {
            for b in &outputs {
                if a != b && Path::new(b).starts_with(Path::new(a)) {
                    return Err(format!("overlapping output paths: {a} and {b}"));
                }
            }
        }
        Ok(())
    }
}
