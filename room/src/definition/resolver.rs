//! Bounded filesystem discovery and depth-first composition.
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use crate::definition::hash::Sha256;
use crate::definition::{
    Catalog, Diagnostic, Entry, ExportReceipt, MAX_DEPTH, MAX_FILE_BYTES, MAX_FILES,
    MAX_TOTAL_BYTES, Plan, Resolved, Roots, Source, Status, jsonc, validate,
};

/// Reusable read-only resolver. Each operation rereads files; there is no cache.
#[derive(Clone, Debug)]
pub struct Resolver {
    roots: Roots,
}

#[derive(Clone)]
struct Location {
    path: PathBuf,
    root: PathBuf,
    prefix: String,
}
impl Location {
    fn identity(&self) -> String {
        let relative = self
            .path
            .strip_prefix(&self.root)
            .expect("contained location");
        format!(
            "{}{}",
            self.prefix,
            relative
                .components()
                .map(|part| part.as_os_str().to_str().expect("validated UTF-8 path"))
                .collect::<Vec<_>>()
                .join("/")
        )
    }
}

impl Resolver {
    /// Bind explicit roots. Missing optional roots are allowed until referenced.
    pub fn new(roots: Roots) -> Self {
        Self { roots }
    }

    /// Resolve an explicit `project:`, `global:` or `builtin:` entry reference.
    /// Returns exact captured source bytes and never evaluates hook commands.
    pub fn inspect(&self, reference: &str) -> Result<Resolved, Diagnostic> {
        let location = self.entry(reference)?;
        self.inspect_location(location, reference)
            .map(|(resolved, _)| resolved)
    }

    /// Resolve a standalone directory containing `devcontainer.json` and relative-only fragments.
    /// Rejects `global:` and `builtin:` references; used to validate catalog downloads and exports.
    pub fn inspect_standalone(dir: &Path) -> Result<Resolved, Diagnostic> {
        let resolver = Self::new(Roots {
            project: dir.to_path_buf(),
            global: None,
            builtin: None,
        });
        let location = resolver.locate(
            dir,
            &dir.join("devcontainer.json"),
            "standalone:",
            "standalone:devcontainer.json",
        )?;
        resolver
            .inspect_location(location, "standalone:devcontainer.json")
            .map(|(resolved, _)| resolved)
    }

    /// Export a resolved definition and its reachable fragments into a new text directory,
    /// rewriting `global:`/`builtin:` and relative references to local `./` paths without modifying originals.
    pub fn export(&self, reference: &str, out: &Path) -> Result<ExportReceipt, Diagnostic> {
        let location = self.entry(reference)?;
        let (original, nodes) = self.inspect_location(location, reference)?;
        let out_abs = std::path::absolute(out).map_err(|e| io_error(reference, e))?;
        match fs::symlink_metadata(&out_abs) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(Diagnostic::new(
                        "io",
                        reference,
                        "export destination exists and is not a directory",
                    ));
                }
                let mut entries = fs::read_dir(&out_abs).map_err(|e| io_error(reference, e))?;
                if entries
                    .next()
                    .transpose()
                    .map_err(|e| io_error(reference, e))?
                    .is_some()
                {
                    return Err(Diagnostic::new(
                        "io",
                        reference,
                        "export destination already exists and is not empty",
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = out_abs.parent() {
                    fs::create_dir_all(parent).map_err(|e| io_error(reference, e))?;
                }
            }
            Err(e) => return Err(io_error(reference, e)),
        }

        let entry_path = nodes.last().expect("at least entry node").path.clone();
        let mut rel_paths: HashMap<PathBuf, String> = HashMap::new();
        let mut layer_index = 1usize;
        for node in &nodes {
            if node.path == entry_path {
                rel_paths.insert(node.path.clone(), "devcontainer.json".into());
            } else {
                let ext = match node.path.extension().and_then(|s| s.to_str()) {
                    Some("jsonc") => "jsonc",
                    _ => "json",
                };
                rel_paths.insert(node.path.clone(), format!("layers/{layer_index:03}.{ext}"));
                layer_index += 1;
            }
        }

        let part =
            crate::definition::fs::PartDir::beside(&out_abs).map_err(|e| io_error(reference, e))?;
        let mut exported_files = Vec::with_capacity(nodes.len());
        for node in &nodes {
            let rel = &rel_paths[&node.path];
            let rewritten = if node.parents.is_empty() {
                node.text.clone()
            } else {
                let from_in_layers = rel.starts_with("layers/");
                let new_parents: Vec<String> = node
                    .parents
                    .iter()
                    .map(|p| {
                        let target_rel = &rel_paths[p];
                        if from_in_layers {
                            if let Some(rest) = target_rel.strip_prefix("layers/") {
                                format!("./{rest}")
                            } else {
                                format!("../{target_rel}")
                            }
                        } else {
                            format!("./{target_rel}")
                        }
                    })
                    .collect();
                let updated =
                    jsonc::replace_extends_array(&node.text, &new_parents).ok_or_else(|| {
                        Diagnostic::new(
                            "syntax",
                            &node.identity,
                            "could not rewrite customizations.kai.extends while preserving text",
                        )
                    })?;
                validate::validate(jsonc::parse(&updated, rel)?, rel)?;
                updated
            };
            let dest = part.path().join(rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| io_error(reference, e))?;
            }
            fs::write(&dest, rewritten.as_bytes()).map_err(|e| io_error(reference, e))?;
            exported_files.push(rel.clone());
        }

        let verified = Self::inspect_standalone(part.path())?;
        if !plans_match(
            &original.plan,
            &verified.plan,
            original.reference != verified.reference,
        ) {
            return Err(Diagnostic::new(
                "invalid_file",
                reference,
                "exported plan differs from original resolved plan",
            ));
        }
        part.keep().map_err(|e| io_error(reference, e))?;
        if let Some(parent) = out_abs.parent() {
            crate::definition::fs::sync_dir(parent).map_err(|e| io_error(reference, e))?;
        }
        Ok(ExportReceipt {
            format: crate::definition::wire::format("export"),
            reference: reference.into(),
            source_revision: original.source_revision,
            exported_revision: verified.source_revision,
            output: out_abs,
            files: exported_files,
        })
    }

    fn inspect_location(
        &self,
        location: Location,
        reference: &str,
    ) -> Result<(Resolved, Vec<VisitedNode>), Diagnostic> {
        let mut state = Walk {
            resolver: self,
            active: vec![],
            visited: HashMap::new(),
            sources: vec![],
            nodes: vec![],
            total: 0,
            plan: Plan::default(),
        };
        state.visit(location, 0)?;
        if state.plan.image.is_empty() {
            return Err(Diagnostic::new(
                "missing_image",
                reference,
                "composition requires a digest-pinned image",
            ));
        }
        if state.plan.name.is_empty() {
            state.plan.name = reference.to_owned();
        }
        let mut hash = Sha256::new();
        hash.update(b"kai-environment-sources/1\0");
        for source in &state.sources {
            for bytes in [source.identity.as_bytes(), source.text.as_bytes()] {
                hash.update(&(bytes.len() as u64).to_be_bytes());
                hash.update(bytes);
            }
        }
        Ok((
            Resolved {
                format: crate::definition::wire::format("resolved"),
                support_profile: crate::definition::wire::SUPPORT_PROFILE.into(),
                reference: reference.into(),
                source_revision: hash.finish(),
                sources: state.sources,
                plan: state.plan,
            },
            state.nodes,
        ))
    }

    /// Discover the standard project paths and one level of global/built-in IDs.
    /// Invalid rows and root diagnostics are retained independently.
    pub fn list(&self) -> Catalog {
        let mut catalog = Catalog {
            format: crate::definition::wire::format("list"),
            entries: vec![],
            diagnostics: vec![],
        };
        let mut project = BTreeSet::new();
        for path in [".devcontainer/devcontainer.json", ".devcontainer.json"] {
            self.candidate(
                &self.roots.project.join(path),
                format!("project:{path}"),
                &mut project,
                &mut catalog.diagnostics,
            );
        }
        match fs::canonicalize(&self.roots.project) {
            Ok(root) => self.scan(
                &root.join(".devcontainer"),
                &root,
                "project:.devcontainer/",
                &mut project,
                &mut catalog.diagnostics,
            ),
            Err(e) => catalog.diagnostics.push(io_error("project:", e)),
        }
        self.rows(project, &mut catalog);
        for (scope, root) in [
            ("global", &self.roots.global),
            ("builtin", &self.roots.builtin),
        ] {
            if let Some(root) = root {
                let mut refs = BTreeSet::new();
                match fs::canonicalize(root) {
                    Ok(canonical) => self.scan(
                        &canonical,
                        &canonical,
                        &format!("{scope}:"),
                        &mut refs,
                        &mut catalog.diagnostics,
                    ),
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            && fs::symlink_metadata(root).is_err() => {}
                    Err(e) => catalog.diagnostics.push(io_error(&format!("{scope}:"), e)),
                }
                self.rows(refs, &mut catalog);
            }
        }
        catalog
    }

    fn rows(&self, references: BTreeSet<String>, catalog: &mut Catalog) {
        for reference in references {
            let scope = reference
                .split(':')
                .next()
                .expect("scoped reference")
                .to_owned();
            let entry = match self.inspect(&reference) {
                Ok(resolved) => Entry {
                    reference,
                    scope,
                    name: resolved.plan.name,
                    status: Status::Valid,
                    source_revision: Some(resolved.source_revision),
                    error: None,
                },
                Err(error) => Entry {
                    name: reference.clone(),
                    reference,
                    scope,
                    status: if error.code.starts_with("unsupported_") {
                        Status::Unsupported
                    } else {
                        Status::Invalid
                    },
                    source_revision: None,
                    error: Some(error),
                },
            };
            catalog.entries.push(entry);
        }
    }

    fn candidate(
        &self,
        path: &Path,
        reference: String,
        refs: &mut BTreeSet<String>,
        errors: &mut Vec<Diagnostic>,
    ) {
        match fs::symlink_metadata(path) {
            Ok(_) => {
                refs.insert(reference);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => {
                errors.push(io_error(&reference, e));
                refs.insert(reference);
            }
        }
    }

    fn scan(
        &self,
        directory: &Path,
        boundary: &Path,
        prefix: &str,
        refs: &mut BTreeSet<String>,
        errors: &mut Vec<Diagnostic>,
    ) {
        let canonical = match fs::canonicalize(directory) {
            Ok(p) if p.starts_with(boundary) => p,
            Ok(_) => {
                errors.push(Diagnostic::new(
                    "outside_root",
                    prefix,
                    "discovery directory escapes its root",
                ));
                return;
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && fs::symlink_metadata(directory).is_err() =>
            {
                return;
            }
            Err(e) => {
                errors.push(io_error(prefix, e));
                return;
            }
        };
        let entries = match fs::read_dir(canonical) {
            Ok(e) => e,
            Err(e) => {
                errors.push(io_error(prefix, e));
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    errors.push(io_error(prefix, e));
                    continue;
                }
            };
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                errors.push(Diagnostic::new(
                    "invalid_reference",
                    prefix,
                    "non-UTF-8 definition name",
                ));
                continue;
            };
            let suffix = if prefix.starts_with("project:") {
                "/devcontainer.json"
            } else {
                ""
            };
            // Do not scan ordinary files as directories or follow escaped directories.
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    errors.push(io_error(prefix, e));
                    continue;
                }
            };
            if !meta.is_dir() && !meta.file_type().is_symlink() {
                continue;
            }
            let reference = format!("{prefix}{id}{suffix}");
            match fs::canonicalize(&path) {
                Ok(p) if p.starts_with(boundary) => {
                    self.candidate(&p.join("devcontainer.json"), reference, refs, errors)
                }
                Ok(_) => {
                    refs.insert(reference);
                }
                Err(e) => {
                    errors.push(io_error(&reference, e));
                    refs.insert(reference);
                }
            }
        }
    }

    fn entry(&self, reference: &str) -> Result<Location, Diagnostic> {
        let invalid = || {
            Diagnostic::new(
                "invalid_reference",
                reference,
                "expected a scoped definition entry",
            )
        };
        let Some((scope, id)) = reference.split_once(':') else {
            return Err(invalid());
        };
        match scope {
            "project" => {
                if !project_entry(id) {
                    return Err(invalid());
                }
                self.locate(
                    &self.roots.project,
                    &self.roots.project.join(id),
                    "project:",
                    reference,
                )
            }
            "global" | "builtin" => {
                if !valid_id(id) {
                    return Err(invalid());
                }
                let base = if scope == "global" {
                    &self.roots.global
                } else {
                    &self.roots.builtin
                };
                let base = base.as_ref().ok_or_else(|| {
                    Diagnostic::new(
                        "missing_reference",
                        reference,
                        "scope has no configured root",
                    )
                })?;
                let canonical_base = fs::canonicalize(base).map_err(|e| io_error(reference, e))?;
                let root = fs::canonicalize(base.join(id)).map_err(|e| io_error(reference, e))?;
                if !root.starts_with(&canonical_base) {
                    return Err(Diagnostic::new(
                        "outside_root",
                        reference,
                        "definition directory escapes scope root",
                    ));
                }
                self.locate(
                    &root,
                    &root.join("devcontainer.json"),
                    &format!("{scope}:{id}/"),
                    reference,
                )
            }
            _ => Err(invalid()),
        }
    }

    fn locate(
        &self,
        root: &Path,
        path: &Path,
        prefix: &str,
        reference: &str,
    ) -> Result<Location, Diagnostic> {
        let root = fs::canonicalize(root).map_err(|e| io_error(reference, e))?;
        let path = fs::canonicalize(path).map_err(|e| io_error(reference, e))?;
        if !path.starts_with(&root) {
            return Err(Diagnostic::new(
                "outside_root",
                reference,
                "reference escapes definition root",
            ));
        }
        if !matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("json" | "jsonc")
        ) || path.to_str().is_none()
        {
            return Err(Diagnostic::new(
                "invalid_reference",
                reference,
                "source must be a UTF-8 path to a .json or .jsonc file",
            ));
        }
        Ok(Location {
            root,
            path,
            prefix: prefix.into(),
        })
    }

    fn parent(&self, from: &Location, reference: &str) -> Result<Location, Diagnostic> {
        if reference.starts_with("global:") || reference.starts_with("builtin:") {
            return self.entry(reference);
        }
        if !(reference.starts_with("./") || reference.starts_with("../"))
            || reference.contains(['\\', '\0', ':'])
            || reference.contains("${")
        {
            return Err(Diagnostic::new(
                "invalid_reference",
                &from.identity(),
                "extends requires a relative text path, global:id or builtin:id",
            ));
        }
        self.locate(
            &from.root,
            &from.path.parent().expect("file parent").join(reference),
            &from.prefix,
            reference,
        )
    }
}

struct VisitedNode {
    path: PathBuf,
    identity: String,
    text: String,
    parents: Vec<PathBuf>,
}

fn plans_match(a: &Plan, b: &Plan, allow_default_name_diff: bool) -> bool {
    let name_ok = a.name == b.name || allow_default_name_diff;
    name_ok
        && a.image == b.image
        && a.workspace_folder == b.workspace_folder
        && a.remote_user == b.remote_user
        && a.container_env == b.container_env
        && a.forward_ports == b.forward_ports
        && a.post_create_commands == b.post_create_commands
        && a.post_start_commands == b.post_start_commands
        && a.unapplied_customizations == b.unapplied_customizations
        && a.user_env_probe == b.user_env_probe
        && a.update_remote_user_uid == b.update_remote_user_uid
        && a.shutdown_action == b.shutdown_action
        && a.override_command == b.override_command
        && a.wait_for == b.wait_for
}

struct Walk<'a> {
    resolver: &'a Resolver,
    active: Vec<Location>,
    visited: HashMap<PathBuf, usize>, // longest path below a previously applied node
    sources: Vec<Source>,
    nodes: Vec<VisitedNode>,
    total: usize,
    plan: Plan,
}
impl Walk<'_> {
    fn visit(&mut self, location: Location, depth: usize) -> Result<usize, Diagnostic> {
        let id = location.identity();
        let chain: Vec<_> = self
            .active
            .iter()
            .map(Location::identity)
            .chain(std::iter::once(id.clone()))
            .collect();
        self.visit_inner(location, depth).map_err(|mut e| {
            if e.chain.is_empty() {
                e.chain = chain;
            }
            e
        })
    }
    fn visit_inner(&mut self, location: Location, depth: usize) -> Result<usize, Diagnostic> {
        let id = location.identity();
        if depth > MAX_DEPTH {
            return Err(Diagnostic::new(
                "limit",
                &id,
                "reference depth exceeds 16 edges",
            ));
        }
        if self.active.iter().any(|a| a.path == location.path) {
            return Err(Diagnostic::new("cycle", &id, "reference cycle"));
        }
        if let Some(&height) = self.visited.get(&location.path) {
            if depth + height > MAX_DEPTH {
                return Err(Diagnostic::new(
                    "limit",
                    &id,
                    "reference depth exceeds 16 edges",
                ));
            }
            return Ok(height);
        }
        if self.visited.len() + self.active.len() >= MAX_FILES {
            return Err(Diagnostic::new("limit", &id, "source count exceeds 32"));
        }
        let meta = fs::metadata(&location.path).map_err(|e| io_error(&id, e))?;
        if !meta.is_file() {
            return Err(Diagnostic::new(
                "invalid_file",
                &id,
                "source is not a regular file",
            ));
        }
        if meta.len() > MAX_FILE_BYTES as u64 {
            return Err(Diagnostic::new("limit", &id, "source exceeds 64 KiB"));
        }
        let file = fs::File::open(&location.path).map_err(|e| io_error(&id, e))?;
        let mut bytes = Vec::new();
        file.take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| io_error(&id, e))?;
        self.total += bytes.len();
        if bytes.len() > MAX_FILE_BYTES || self.total > MAX_TOTAL_BYTES {
            return Err(Diagnostic::new("limit", &id, "source byte limit exceeded"));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| Diagnostic::new("invalid_utf8", &id, "source is not UTF-8"))?;
        let fragment = validate::validate(jsonc::parse(&text, &id)?, &id)?;
        self.active.push(location.clone());
        let mut height = 0;
        let mut parent_paths = Vec::with_capacity(fragment.parents.len());
        for reference in &fragment.parents {
            let parent = self
                .resolver
                .parent(&location, reference)
                .map_err(|mut e| {
                    e.chain = self
                        .active
                        .iter()
                        .map(Location::identity)
                        .chain(std::iter::once(reference.clone()))
                        .collect();
                    e
                })?;
            parent_paths.push(parent.path.clone());
            height = height.max(1 + self.visit(parent, depth + 1)?);
        }
        validate::merge(&mut self.plan, &fragment, &id)?;
        self.sources.push(Source {
            identity: id.clone(),
            text: text.clone(),
        });
        self.nodes.push(VisitedNode {
            path: location.path.clone(),
            identity: id,
            text,
            parents: parent_paths,
        });
        self.active.pop();
        self.visited.insert(location.path, height);
        Ok(height)
    }
}
fn io_error(source: &str, e: std::io::Error) -> Diagnostic {
    Diagnostic::new(
        if e.kind() == std::io::ErrorKind::NotFound {
            "missing_reference"
        } else {
            "io"
        },
        source,
        e.to_string(),
    )
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && !id.ends_with('-')
        && !id.contains("--")
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn project_entry(path: &str) -> bool {
    if matches!(
        path,
        ".devcontainer.json" | ".devcontainer/devcontainer.json"
    ) {
        return true;
    }
    let parts: Vec<_> = Path::new(path).components().collect();
    if parts.len() != 3 || path.contains(['\\', ':']) {
        return false;
    }
    let raw: Vec<_> = path.split('/').collect();
    raw.len() == 3
        && raw[0] == ".devcontainer"
        && valid_id(raw[1])
        && raw[2] == "devcontainer.json"
        && parts.iter().all(|p| matches!(p, Component::Normal(_)))
}
