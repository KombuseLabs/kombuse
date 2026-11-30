//! Deterministic diagrams from explicitly supplied Rust source and manifests.
//!
//! `analyze` and `render` accept in-memory data. `Project` is the filesystem
//! adapter; it reads no transcripts, runs no source and invokes no compiler.
mod config;
mod render;
mod source;

pub use config::{Acknowledgement, Config, View};
pub use render::{ResultView, render};
pub use source::{Diagnostic, Edge, Files, Item, Location, Member, Model, analyze};
use std::io::Write;
use std::path::{Path, PathBuf};

/// A configured project, with its acquired immutable source model.
pub struct Project {
    pub config: Config,
    pub model: Model,
    root: PathBuf,
    config_name: String,
}
impl Project {
    pub fn load(path: &Path) -> Result<Self, String> {
        let config: Config =
            toml::from_str(&std::fs::read_to_string(path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        config.validate()?;
        let root = path
            .parent()
            .unwrap_or(Path::new("."))
            .join(&config.root)
            .canonicalize()
            .map_err(|e| e.to_string())?;
        let absolute = path.canonicalize().map_err(|e| e.to_string())?;
        let config_name = absolute
            .strip_prefix(&root)
            .map_err(|_| "config must be inside root")?
            .to_string_lossy()
            .replace('\\', "/");
        let files = source::read_files(&root, &config)?;
        let model = analyze(&config, &files)?;
        Ok(Self {
            config,
            model,
            root,
            config_name,
        })
    }
    pub fn views(&self, selected: Option<&str>) -> Result<Vec<ResultView>, String> {
        if selected.is_some_and(|name| !self.config.views.iter().any(|v| v.id == name)) {
            return Err("unknown view".into());
        }
        self.config
            .views
            .iter()
            .filter(|v| selected.is_none_or(|name| v.id == name))
            .map(|v| render(&self.config, v, &self.model, &self.config_name))
            .collect()
    }
    fn output(&self, view: &str) -> Result<PathBuf, String> {
        let v = self
            .config
            .views
            .iter()
            .find(|v| v.id == view)
            .ok_or("unknown view")?;
        let path = self.root.join(&self.config.output_root).join(&v.output);
        // Check every existing ancestor, including the destination, before writing.
        for ancestor in path.ancestors().take_while(|p| p.starts_with(&self.root)) {
            if ancestor.exists()
                && !ancestor
                    .canonicalize()
                    .map_err(|e| e.to_string())?
                    .starts_with(&self.root)
            {
                return Err("output symlink escapes root".into());
            }
        }
        Ok(path)
    }
    pub fn write(&self, views: &[ResultView]) -> Result<(), String> {
        if views.iter().any(|v| !v.unacknowledged.is_empty()) {
            return Err("unacknowledged coverage gaps; no output written".into());
        }
        let paths: Vec<_> = views
            .iter()
            .map(|v| self.output(&v.view))
            .collect::<Result<_, _>>()?;
        for (v, path) in views.iter().zip(paths) {
            std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
            let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())
                .map_err(|e| e.to_string())?;
            file.write_all(v.markdown.as_bytes())
                .map_err(|e| e.to_string())?;
            file.as_file().sync_all().map_err(|e| e.to_string())?;
            file.persist(path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    pub fn check(&self, views: &[ResultView]) -> Result<Vec<String>, String> {
        let mut problems = Vec::new();
        for v in views {
            for d in &v.unacknowledged {
                problems.push(format!("{}: {}: {}", d.scope, d.code, d.message));
            }
            let path = self.output(&v.view)?;
            match std::fs::read_to_string(&path) {
                Ok(text) if text == v.markdown => {}
                Ok(_) => problems.push(format!(
                    "stale {}",
                    path.strip_prefix(&self.root).unwrap().display()
                )),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => problems.push(format!(
                    "missing {}",
                    path.strip_prefix(&self.root).unwrap().display()
                )),
                Err(e) => return Err(e.to_string()),
            }
        }
        let crates = self
            .model
            .packages
            .iter()
            .map(|p| {
                (
                    p.name.clone(),
                    Path::new(&p.manifest)
                        .parent()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                )
            })
            .collect();
        let checker = crate::check::Checker::new(&self.root).with_layout(crates, Vec::new());
        for file in &self.config.handwritten {
            problems.extend(
                checker
                    .check_file(Path::new(file))
                    .into_iter()
                    .map(|p| p.to_string()),
            );
        }
        Ok(problems)
    }
}
