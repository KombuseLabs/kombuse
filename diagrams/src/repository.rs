//! Manifest graph and handwritten-document checks for external CLI consumers.
//!
//! Consumer layout and architecture rules live in `diagrams-repository/1`.
//! No Rust package is compiled and no source program is executed.

use crate::{check::Checker, graph};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema: String,
    root: String,
    crates: String,
    graph: Graph,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    leaves: Vec<Rule>,
    #[serde(default)]
    forbidden: Vec<Rule>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Graph {
    page: String,
    generator: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    name: String,
    reason: String,
}

fn relative(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
        && !path.contains('\\')
        && Path::new(path)
            .components()
            .all(|p| matches!(p, Component::Normal(_)))
}
fn confined(root: &Path, path: &str) -> Result<PathBuf, String> {
    if !relative(path) {
        return Err(format!("expected a normalized relative path: {path}"));
    }
    let full = root
        .join(path)
        .canonicalize()
        .map_err(|e| format!("{path}: {e}"))?;
    if !full.starts_with(root) {
        return Err(format!("path escapes root: {path}"));
    }
    Ok(full)
}

/// Check all discovered Markdown plus the declared crate graph and policies.
///
/// Returns findings (CLI exit 1), or an invalid-input/I/O error (exit 2).
/// With `write`, only the configured graph block is replaced, atomically, and
/// only after every other check passes. The page must already contain its block.
pub fn check(config: &Path, write: bool) -> Result<Vec<String>, String> {
    let path = config;
    let config: Config = toml::from_str(&std::fs::read_to_string(path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let root = path
        .parent()
        .unwrap_or(Path::new("."))
        .join(&config.root)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if !path
        .canonicalize()
        .map_err(|e| e.to_string())?
        .starts_with(&root)
    {
        return Err("config must be inside root".into());
    }
    if config.schema != "diagrams-repository/1"
        || config.exclude.iter().any(|p| !relative(p))
        || config
            .leaves
            .iter()
            .chain(&config.forbidden)
            .any(|r| r.name.is_empty() || r.reason.trim().is_empty())
    {
        return Err("invalid diagrams-repository/1 configuration".into());
    }
    let root = root.as_path();
    let crates_dir = confined(root, &config.crates)?;
    let page_path = confined(root, &config.graph.page)?;
    let generator = confined(root, &config.graph.generator)?;
    if !generator.is_file() {
        return Err("graph generator must be a file".into());
    }
    let mut manifests = Vec::new();
    for entry in std::fs::read_dir(crates_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().map_err(|e| e.to_string())?.is_symlink() {
            return Err("crate discovery does not follow symlinks".into());
        }
        let path = entry.path().join("Cargo.toml");
        if path.is_file() {
            let path = path.canonicalize().map_err(|e| e.to_string())?;
            if !path.starts_with(root) {
                return Err("manifest escapes root".into());
            }
            manifests.push(path);
        }
    }
    manifests.sort();
    if manifests.is_empty() {
        return Err("no crate manifests discovered".into());
    }
    let workspace = graph::read(&manifests)?;
    let leaves: Vec<_> = config
        .leaves
        .iter()
        .map(|r| (r.name.as_str(), r.reason.as_str()))
        .collect();
    for rule in &config.leaves {
        if !workspace.crates.contains_key(&rule.name) {
            return Err(format!("leaf rule names unknown crate {}", rule.name));
        }
    }
    let mut findings = graph::rule_violations(&workspace, &leaves, &[]);
    let mut crates = BTreeMap::new();
    let workspace_manifest = root.join("Cargo.toml");
    let workspace_table: toml::Value =
        toml::from_str(&std::fs::read_to_string(workspace_manifest).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    for manifest in &manifests {
        let table: toml::Value =
            toml::from_str(&std::fs::read_to_string(manifest).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let name = table["package"]["name"]
            .as_str()
            .ok_or("missing package name")?;
        crates.insert(
            name.into(),
            manifest
                .parent()
                .unwrap()
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
        let mut tables = vec![&table];
        if let Some(targets) = table.get("target").and_then(|t| t.as_table()) {
            tables.extend(targets.values());
        }
        for table in tables {
            for section in ["dependencies", "build-dependencies"] {
                if let Some(deps) = table.get(section).and_then(|t| t.as_table()) {
                    for (alias, decl) in deps {
                        let decl = if decl.get("workspace").and_then(|v| v.as_bool()) == Some(true)
                        {
                            workspace_table
                                .get("workspace")
                                .and_then(|v| v.get("dependencies"))
                                .and_then(|v| v.get(alias))
                                .ok_or_else(|| format!("missing workspace dependency {alias}"))?
                        } else {
                            decl
                        };
                        let package = decl
                            .get("package")
                            .and_then(|v| v.as_str())
                            .unwrap_or(alias);
                        for rule in &config.forbidden {
                            if package == rule.name {
                                findings
                                    .push(format!("{name} depends on {package}: {}", rule.reason));
                            }
                        }
                    }
                }
            }
        }
    }
    let page = std::fs::read_to_string(&page_path).map_err(|e| e.to_string())?;
    let expected = graph::flowchart(&workspace, &config.graph.generator);
    let actual = graph::generated_text(&page, &config.graph.generator)?;
    let checker = Checker::new(root).with_layout(crates, config.exclude);
    let markdown = checker.markdown_files();
    let mut seen = BTreeSet::new();
    if !markdown.iter().any(|p| p == Path::new(&config.graph.page)) {
        return Err("graph page excluded from Markdown discovery".into());
    }
    for path in markdown {
        let full = confined(root, &path.to_string_lossy())?;
        if !seen.insert(full) {
            continue;
        }
        findings.extend(checker.check_file(&path).into_iter().map(|f| f.to_string()));
    }
    if actual != expected {
        if write && findings.is_empty() {
            let next = graph::replace_block(&page, &expected, &config.graph.generator)?;
            let mut file = tempfile::NamedTempFile::new_in(page_path.parent().unwrap())
                .map_err(|e| e.to_string())?;
            file.write_all(next.as_bytes()).map_err(|e| e.to_string())?;
            file.as_file().sync_all().map_err(|e| e.to_string())?;
            file.persist(page_path).map_err(|e| e.to_string())?;
        } else {
            findings.push(format!("stale {}", config.graph.page));
        }
    }
    Ok(findings)
}
