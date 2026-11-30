use super::config::Config;
use quote::ToTokens;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use syn::spanned::Spanned;
use syn::visit::Visit;

/// Immutable input bytes, with paths relative to the caller's source root.
pub type Files = BTreeMap<String, String>;

/// A source location. It never contains an absolute host path.
#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    pub path: String,
    pub line: usize,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Diagnostic {
    pub code: String,
    pub severity: String,
    pub scope: String,
    pub message: String,
    pub at: Location,
}
#[derive(Clone, Debug, Serialize)]
pub struct Member {
    pub name: String,
    pub text: String,
    pub public: bool,
    pub refs: Vec<String>,
    pub cfg: Vec<String>,
    pub at: Location,
}
#[derive(Clone, Debug, Serialize)]
pub struct Item {
    pub id: String,
    pub module: String,
    pub name: String,
    pub kind: String,
    pub declaration: String,
    pub public: bool,
    pub fields: Vec<Member>,
    pub methods: Vec<Member>,
    pub generics: Vec<String>,
    pub cfg: Vec<String>,
    pub at: Location,
}
#[derive(Clone, Debug, Serialize)]
pub struct Module {
    pub id: String,
    pub at: Location,
    pub cfg: Vec<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Dependency {
    pub alias: String,
    pub package: String,
    pub kind: String,
    pub condition: Option<String>,
    pub optional: bool,
    pub local: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct Package {
    pub name: String,
    pub library_name: String,
    pub manifest: String,
    pub dependencies: Vec<Dependency>,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: String,
    pub label: String,
    pub at: Location,
}
#[derive(Clone, Debug, Serialize, Default)]
pub struct Model {
    pub files: BTreeMap<String, FileEvidence>,
    pub packages: Vec<Package>,
    pub modules: BTreeMap<String, Module>,
    pub items: BTreeMap<String, Item>,
    pub edges: BTreeSet<Edge>,
    pub diagnostics: BTreeSet<Diagnostic>,
    pub source_digest: String,
    #[serde(skip)]
    imports: Vec<Import>,
    #[serde(skip)]
    references: Vec<Reference>,
    #[serde(skip)]
    implementations: Vec<Implementation>,
}
/// Byte provenance for one supplied source or manifest, without embedding its body.
#[derive(Clone, Debug, Serialize)]
pub struct FileEvidence {
    pub sha256: String,
    pub bytes: usize,
}
#[derive(Clone, Debug)]
struct Import {
    module: String,
    alias: String,
    path: String,
    at: Location,
}
#[derive(Clone, Debug)]
struct Reference {
    module: String,
    path: String,
    at: Location,
    kind: String,
}
#[derive(Clone, Debug)]
struct Implementation {
    module: String,
    path: String,
    trait_path: Option<String>,
    methods: Vec<Member>,
    at: Location,
}

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn text(t: &impl ToTokens) -> String {
    t.to_token_stream().to_string()
}
fn name(i: &syn::Ident) -> String {
    i.to_string().trim_start_matches("r#").to_string()
}
fn path(p: &syn::Path) -> String {
    p.segments
        .iter()
        .map(|s| name(&s.ident))
        .collect::<Vec<_>>()
        .join("::")
}
fn is_public(v: &syn::Visibility) -> bool {
    matches!(v, syn::Visibility::Public(_))
}
fn at(file: &str, node: &impl Spanned) -> Location {
    Location {
        path: file.into(),
        line: node.span().start().line,
    }
}
fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("test")
            || (a.path().is_ident("cfg")
                && a.parse_args::<syn::Path>()
                    .is_ok_and(|p| p.is_ident("test")))
    })
}
fn conditions(attrs: &[syn::Attribute]) -> Vec<String> {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
        .map(text)
        .collect()
}
fn attrs(i: &syn::Item) -> &[syn::Attribute] {
    match i {
        syn::Item::Struct(x) => &x.attrs,
        syn::Item::Enum(x) => &x.attrs,
        syn::Item::Trait(x) => &x.attrs,
        syn::Item::Type(x) => &x.attrs,
        syn::Item::Mod(x) => &x.attrs,
        syn::Item::Impl(x) => &x.attrs,
        syn::Item::Fn(x) => &x.attrs,
        syn::Item::Use(x) => &x.attrs,
        syn::Item::Macro(x) => &x.attrs,
        syn::Item::Const(x) => &x.attrs,
        syn::Item::Static(x) => &x.attrs,
        syn::Item::Union(x) => &x.attrs,
        _ => &[],
    }
}
#[derive(Default)]
struct Types(Vec<String>);
impl<'ast> Visit<'ast> for Types {
    fn visit_type_path(&mut self, p: &'ast syn::TypePath) {
        self.0.push(path(&p.path));
        syn::visit::visit_type_path(self, p);
    }
}
fn refs(ty: &syn::Type) -> Vec<String> {
    let mut r = Types::default();
    r.visit_type(ty);
    r.0.sort();
    r.0.dedup();
    r.0
}
fn field(file: &str, f: &syn::Field, index: usize) -> Member {
    let n = f.ident.as_ref().map(name).unwrap_or(index.to_string());
    Member {
        name: n.clone(),
        text: format!("{n}: {}", text(&f.ty)),
        public: is_public(&f.vis),
        refs: refs(&f.ty),
        cfg: conditions(&f.attrs),
        at: at(file, f),
    }
}
fn method(file: &str, s: &syn::Signature, public: bool, attrs: &[syn::Attribute]) -> Member {
    Member {
        name: name(&s.ident),
        text: text(s),
        public,
        refs: Vec::new(),
        cfg: conditions(attrs),
        at: at(file, s),
    }
}
fn normalized(p: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            std::path::Component::Normal(v) => parts.push(v.to_string_lossy().into_owned()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err("source path escapes root".into());
                }
            }
            _ => return Err("absolute source path".into()),
        }
    }
    Ok(parts.join("/"))
}

/// Parse supplied source bytes. Missing modules are errors, never empty scans.
pub fn analyze(config: &Config, files: &Files) -> Result<Model, String> {
    config.validate()?;
    if files.keys().any(|p| !super::config::relative(p)) {
        return Err("source paths must be relative and normalized".into());
    }
    if files.len() > config.max_files
        || files.values().map(String::len).sum::<usize>() > config.max_bytes
    {
        return Err("source set exceeds configured file/byte limit".into());
    }
    let mut model = Model::default();
    let mut names = BTreeSet::new();
    for manifest in &config.manifests {
        let t: toml::Value = toml::from_str(
            files
                .get(manifest)
                .ok_or_else(|| format!("missing {manifest}"))?,
        )
        .map_err(|e| format!("{manifest}: {e}"))?;
        let n = t
            .get("package")
            .and_then(|x| x.get("name"))
            .and_then(|x| x.as_str())
            .ok_or_else(|| format!("{manifest}: missing package.name"))?
            .to_string();
        if !names.insert(n.clone()) {
            return Err(format!(
                "duplicate package name {n}; select unambiguous manifests"
            ));
        }
        let workspace = files
            .get("Cargo.toml")
            .and_then(|s| toml::from_str::<toml::Value>(s).ok());
        let mut dependencies = Vec::new();
        collect_dependencies(&t, workspace.as_ref(), None, &mut dependencies)?;
        if let Some(ts) = t.get("target").and_then(|x| x.as_table()) {
            for (condition, table) in ts {
                collect_dependencies(
                    table,
                    workspace.as_ref(),
                    Some(condition.clone()),
                    &mut dependencies,
                )?;
            }
        }
        dependencies.sort_by(|a, b| {
            (&a.kind, &a.alias, &a.condition).cmp(&(&b.kind, &b.alias, &b.condition))
        });
        model.packages.push(Package {
            name: n.clone(),
            library_name: t
                .get("lib")
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| n.replace('-', "_")),
            manifest: manifest.clone(),
            dependencies,
        });
        let dir = Path::new(manifest).parent().unwrap();
        for requested in &config.targets {
            let (target, entry) = if requested == "lib" {
                let entry = t
                    .get("lib")
                    .and_then(|x| x.get("path"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("src/lib.rs");
                ("lib".into(), normalized(&dir.join(entry))?)
            } else if let Some(bin) = requested.strip_prefix("bin:") {
                let explicit = t
                    .get("bin")
                    .and_then(|x| x.as_array())
                    .into_iter()
                    .flatten()
                    .find(|b| b.get("name").and_then(|x| x.as_str()) == Some(bin));
                let entry = if let Some(p) = explicit
                    .and_then(|b| b.get("path"))
                    .and_then(|x| x.as_str())
                {
                    p.to_string()
                } else if bin == n {
                    "src/main.rs".into()
                } else if files.contains_key(&normalized(&dir.join(format!("src/bin/{bin}.rs")))?) {
                    format!("src/bin/{bin}.rs")
                } else {
                    format!("src/bin/{bin}/main.rs")
                };
                (format!("bin:{bin}"), normalized(&dir.join(entry))?)
            } else {
                return Err(format!(
                    "unsupported target {requested}: use lib or bin:NAME"
                ));
            };
            // A target selection applies to packages where the target exists; at least one must exist globally.
            if !files.contains_key(&entry) {
                continue;
            }
            let module = format!("{n}::{target}");
            let child = Path::new(&entry).parent().unwrap().to_path_buf();
            model.file(files, &entry, &module, &child, &[], &mut BTreeSet::new())?;
        }
    }
    for target in &config.targets {
        if !model
            .modules
            .keys()
            .any(|id| id.ends_with(&format!("::{target}")))
        {
            return Err(format!("selected target {target} has no source entry"));
        }
    }
    if model.modules.is_empty() {
        return Err("no Rust targets found".into());
    }
    model.packages.sort_by(|a, b| a.manifest.cmp(&b.manifest));
    model.source_digest = hash(&serde_json::to_vec(files).map_err(|e| e.to_string())?);
    model.files = files
        .iter()
        .map(|(path, text)| {
            (
                path.clone(),
                FileEvidence {
                    sha256: hash(text.as_bytes()),
                    bytes: text.len(),
                },
            )
        })
        .collect();
    model.finish();
    Ok(model)
}
fn collect_dependencies(
    t: &toml::Value,
    workspace: Option<&toml::Value>,
    condition: Option<String>,
    out: &mut Vec<Dependency>,
) -> Result<(), String> {
    for (section, kind) in [
        ("dependencies", "normal"),
        ("dev-dependencies", "dev"),
        ("build-dependencies", "build"),
    ] {
        if let Some(deps) = t.get(section).and_then(|x| x.as_table()) {
            for (alias, v) in deps {
                let inherited = v.get("workspace").and_then(|x| x.as_bool()) == Some(true);
                let declaration = if inherited {
                    workspace
                        .and_then(|w| w.get("workspace"))
                        .and_then(|w| w.get("dependencies"))
                        .and_then(|w| w.get(alias))
                        .ok_or_else(|| format!("missing workspace dependency {alias}"))?
                } else {
                    v
                };
                out.push(Dependency {
                    alias: alias.replace('-', "_"),
                    package: declaration
                        .get("package")
                        .and_then(|x| x.as_str())
                        .unwrap_or(alias)
                        .into(),
                    kind: kind.into(),
                    condition: condition.clone(),
                    optional: v.get("optional").and_then(|x| x.as_bool()).unwrap_or(false),
                    local: declaration.get("path").is_some(),
                });
            }
        }
    }
    Ok(())
}
impl Model {
    fn diagnostic(&mut self, code: &str, scope: &str, message: impl Into<String>, at: Location) {
        self.diagnostics.insert(Diagnostic {
            code: code.into(),
            severity: "error".into(),
            scope: scope.into(),
            message: message.into(),
            at,
        });
    }
    fn file(
        &mut self,
        files: &Files,
        file: &str,
        module: &str,
        child: &Path,
        inherited: &[String],
        active: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        if !active.insert(file.into()) {
            return Err(format!("module cycle at {file}"));
        }
        let src = files
            .get(file)
            .ok_or_else(|| format!("missing module source {file}"))?;
        let ast =
            syn::parse_file(src).map_err(|e| format!("{file}:{}: {e}", e.span().start().line))?;
        self.modules.insert(
            module.into(),
            Module {
                id: module.into(),
                at: Location {
                    path: file.into(),
                    line: 1,
                },
                cfg: inherited.to_vec(),
            },
        );
        self.items_of(files, &ast.items, file, module, child, inherited, active)?;
        active.remove(file);
        Ok(())
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "recursive traversal carries source, module, cfg and cycle context"
    )]
    fn items_of(
        &mut self,
        files: &Files,
        items: &[syn::Item],
        file: &str,
        module: &str,
        child: &Path,
        inherited: &[String],
        active: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        for i in items {
            let attributes = attrs(i);
            if test_only(attributes) {
                continue;
            }
            let mut cfg = inherited.to_vec();
            cfg.extend(conditions(attributes));
            let loc = at(file, i);
            if let syn::Item::Mod(m) = i {
                let id = format!("{module}::{}", name(&m.ident));
                if m.attrs.iter().any(|a| a.path().is_ident("path")) {
                    self.diagnostic(
                        "module-path",
                        &id,
                        "#[path] is not followed in syntax mode",
                        loc,
                    );
                    continue;
                }
                if let Some((_, inner)) = &m.content {
                    self.modules.insert(
                        id.clone(),
                        Module {
                            id: id.clone(),
                            at: loc,
                            cfg: cfg.clone(),
                        },
                    );
                    self.items_of(
                        files,
                        inner,
                        file,
                        &id,
                        &child.join(name(&m.ident)),
                        &cfg,
                        active,
                    )?;
                } else {
                    let flat = normalized(&child.join(format!("{}.rs", m.ident)))?;
                    let nested = normalized(&child.join(name(&m.ident)).join("mod.rs"))?;
                    let entry = match (files.contains_key(&flat), files.contains_key(&nested)) {
                        (true, false) => flat,
                        (false, true) => nested,
                        (true, true) => {
                            return Err(format!("ambiguous module {id}: both {flat} and {nested}"));
                        }
                        _ => {
                            return Err(format!(
                                "missing module {id}: neither {flat} nor {nested}"
                            ));
                        }
                    };
                    self.file(
                        files,
                        &entry,
                        &id,
                        &child.join(name(&m.ident)),
                        &cfg,
                        active,
                    )?;
                }
                continue;
            }
            if let syn::Item::Use(u) = i {
                let mut imports = Vec::new();
                use_tree(&u.tree, Vec::new(), &mut imports);
                for (alias, p) in imports {
                    self.imports.push(Import {
                        module: module.into(),
                        alias,
                        path: p,
                        at: loc.clone(),
                    });
                }
                continue;
            }
            if let syn::Item::Impl(v) = i {
                let mut methods = Vec::new();
                for m in &v.items {
                    match m {
                        syn::ImplItem::Fn(f) if !test_only(&f.attrs) => methods.push(method(
                            file,
                            &f.sig,
                            v.trait_.is_some() || is_public(&f.vis),
                            &f.attrs,
                        )),
                        syn::ImplItem::Type(_) | syn::ImplItem::Const(_) => self.diagnostic(
                            "associated-item",
                            module,
                            "associated item retained only in source; not a diagram member",
                            at(file, m),
                        ),
                        _ => {}
                    }
                }
                for m in &mut methods {
                    m.cfg.extend(cfg.clone());
                }
                if let syn::Type::Path(p) = &*v.self_ty {
                    self.implementations.push(Implementation {
                        module: module.into(),
                        path: path(&p.path),
                        trait_path: v.trait_.as_ref().map(|(p, _)| path(p)),
                        methods,
                        at: loc.clone(),
                    });
                } else {
                    self.diagnostic("impl-target", module, "non-path impl target", loc.clone());
                }
                self.body_references(i, file, module);
                continue;
            }
            let (ident, kind, vis, generics, fields, methods, declaration) = match i {
                syn::Item::Struct(v) => (
                    name(&v.ident),
                    "struct",
                    is_public(&v.vis),
                    Some(&v.generics),
                    v.fields
                        .iter()
                        .enumerate()
                        .map(|(n, f)| field(file, f, n))
                        .collect(),
                    Vec::new(),
                    format!(
                        "struct {}{}",
                        v.ident,
                        format!(
                            "{} {}",
                            text(&v.generics),
                            v.generics
                                .where_clause
                                .as_ref()
                                .map(text)
                                .unwrap_or_default()
                        )
                        .trim()
                    ),
                ),
                syn::Item::Enum(v) => {
                    let fields = v
                        .variants
                        .iter()
                        .map(|var| {
                            let mut rs = Vec::new();
                            for f in &var.fields {
                                rs.extend(refs(&f.ty));
                            }
                            Member {
                                name: name(&var.ident),
                                text: format!("{}{}", var.ident, text(&var.fields)),
                                public: true,
                                refs: rs,
                                cfg: conditions(&var.attrs),
                                at: at(file, var),
                            }
                        })
                        .collect();
                    (
                        name(&v.ident),
                        "enum",
                        is_public(&v.vis),
                        Some(&v.generics),
                        fields,
                        Vec::new(),
                        format!(
                            "enum {}{}",
                            v.ident,
                            format!(
                                "{} {}",
                                text(&v.generics),
                                v.generics
                                    .where_clause
                                    .as_ref()
                                    .map(text)
                                    .unwrap_or_default()
                            )
                            .trim()
                        ),
                    )
                }
                syn::Item::Trait(v) => {
                    let mut methods = Vec::new();
                    for m in &v.items {
                        match m {
                            syn::TraitItem::Fn(f) => {
                                methods.push(method(file, &f.sig, true, &f.attrs))
                            }
                            _ => self.diagnostic(
                                "trait-item",
                                module,
                                "non-method trait item is not expanded",
                                at(file, m),
                            ),
                        }
                    }
                    (
                        name(&v.ident),
                        "trait",
                        is_public(&v.vis),
                        Some(&v.generics),
                        Vec::new(),
                        methods,
                        format!(
                            "trait {}{}: {}",
                            v.ident,
                            format!(
                                "{} {}",
                                text(&v.generics),
                                v.generics
                                    .where_clause
                                    .as_ref()
                                    .map(text)
                                    .unwrap_or_default()
                            )
                            .trim(),
                            text(&v.supertraits)
                        ),
                    )
                }
                syn::Item::Type(v) => (
                    name(&v.ident),
                    "alias",
                    is_public(&v.vis),
                    Some(&v.generics),
                    vec![Member {
                        name: "target".into(),
                        text: format!("target: {}", text(&v.ty)),
                        public: true,
                        refs: refs(&v.ty),
                        cfg: conditions(&v.attrs),
                        at: loc.clone(),
                    }],
                    Vec::new(),
                    format!(
                        "type {}{} = {}",
                        v.ident,
                        format!(
                            "{} {}",
                            text(&v.generics),
                            v.generics
                                .where_clause
                                .as_ref()
                                .map(text)
                                .unwrap_or_default()
                        )
                        .trim(),
                        text(&v.ty)
                    ),
                ),
                syn::Item::Fn(v) => {
                    self.body_references(i, file, module);
                    (
                        name(&v.sig.ident),
                        "function",
                        is_public(&v.vis),
                        Some(&v.sig.generics),
                        Vec::new(),
                        vec![method(file, &v.sig, is_public(&v.vis), &v.attrs)],
                        text(&v.sig),
                    )
                }
                syn::Item::Const(v) => (
                    name(&v.ident),
                    "constant",
                    is_public(&v.vis),
                    None,
                    Vec::new(),
                    Vec::new(),
                    format!("const {}: {}", v.ident, text(&v.ty)),
                ),
                syn::Item::Static(v) => (
                    name(&v.ident),
                    "static",
                    is_public(&v.vis),
                    None,
                    Vec::new(),
                    Vec::new(),
                    format!("static {}: {}", v.ident, text(&v.ty)),
                ),
                syn::Item::Macro(m) => {
                    self.diagnostic(
                        "macro-items",
                        module,
                        format!("item macro {} is not expanded", path(&m.mac.path)),
                        loc,
                    );
                    continue;
                }
                syn::Item::Union(_) => {
                    self.diagnostic("union", module, "unions are not represented", loc);
                    continue;
                }
                _ => continue,
            };
            let mut methods = methods;
            for m in &mut methods {
                m.cfg.extend(cfg.clone());
            }
            let id = format!("{module}::{ident}");
            let generic_names = generics
                .map(|g| {
                    g.params
                        .iter()
                        .filter_map(|p| match p {
                            syn::GenericParam::Type(t) => Some(name(&t.ident)),
                            syn::GenericParam::Const(c) => Some(name(&c.ident)),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let item = Item {
                id: id.clone(),
                module: module.into(),
                name: ident,
                kind: kind.into(),
                declaration,
                public: vis,
                fields,
                methods,
                generics: generic_names,
                cfg,
                at: loc.clone(),
            };
            if self.items.insert(id.clone(), item).is_some() {
                return Err(format!(
                    "duplicate/conditional identity {id}; select a resolved source variant"
                ));
            }
            for a in attributes {
                let n = path(a.path());
                if ![
                    "derive",
                    "doc",
                    "cfg",
                    "cfg_attr",
                    "allow",
                    "deny",
                    "warn",
                    "forbid",
                    "serde",
                    "error",
                    "command",
                    "arg",
                    "non_exhaustive",
                    "repr",
                    "must_use",
                    "inline",
                    "deprecated",
                ]
                .contains(&n.as_str())
                {
                    self.diagnostic(
                        "attribute",
                        &id,
                        format!("attribute {n} is not expanded"),
                        at(file, a),
                    );
                }
            }
        }
        Ok(())
    }
    fn body_references(&mut self, i: &syn::Item, file: &str, module: &str) {
        struct Paths<'a> {
            module: &'a str,
            file: &'a str,
            out: Vec<Reference>,
            local_imports: Vec<(String, String)>,
        }
        impl<'ast> Visit<'ast> for Paths<'_> {
            fn visit_block(&mut self, block: &'ast syn::Block) {
                let saved = self.local_imports.len();
                for statement in &block.stmts {
                    if let syn::Stmt::Item(syn::Item::Use(u)) = statement {
                        use_tree(&u.tree, Vec::new(), &mut self.local_imports);
                    }
                }
                syn::visit::visit_block(self, block);
                self.local_imports.truncate(saved);
            }
            fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
                let mut imports = Vec::new();
                use_tree(&u.tree, Vec::new(), &mut imports);
                for (_, path) in imports {
                    self.out.push(Reference {
                        module: self.module.into(),
                        path,
                        at: at(self.file, u),
                        kind: "import".into(),
                    });
                }
            }
            fn visit_path(&mut self, p: &'ast syn::Path) {
                if p.segments.len() > 1 {
                    let original = path(p);
                    let (head, tail) = original.split_once("::").unwrap();
                    let expanded = self
                        .local_imports
                        .iter()
                        .rev()
                        .find(|(alias, _)| alias == head)
                        .map(|(_, path)| format!("{path}::{tail}"))
                        .unwrap_or(original);
                    self.out.push(Reference {
                        module: self.module.into(),
                        path: expanded,
                        at: at(self.file, p),
                        kind: "reference".into(),
                    });
                }
                syn::visit::visit_path(self, p);
            }
        }
        let mut visitor = Paths {
            module,
            file,
            out: Vec::new(),
            local_imports: Vec::new(),
        };
        visitor.visit_item(i);
        self.references.extend(visitor.out);
    }
    fn resolve(&self, module: &str, p: &str, seen: &mut BTreeSet<String>) -> BTreeSet<String> {
        let key = format!("{module}|{p}");
        if !seen.insert(key.clone()) {
            return BTreeSet::new();
        }
        let result = self.resolve_inner(module, p, seen);
        seen.remove(&key);
        result
    }
    fn resolve_inner(
        &self,
        module: &str,
        p: &str,
        seen: &mut BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let parts: Vec<_> = module.split("::").collect();
        let root = parts[..2].join("::");
        let (head, tail) = p.split_once("::").unwrap_or((p, ""));
        let join = |a: &str, b: &str| {
            if b.is_empty() {
                a.to_string()
            } else {
                format!("{a}::{b}")
            }
        };
        let candidate = match head {
            "crate" => Some(join(&root, tail)),
            "self" => Some(join(module, tail)),
            "super" => module
                .rsplit_once("::")
                .filter(|(parent, _)| parent.contains("::"))
                .map(|(parent, _)| join(parent, tail)),
            _ => None,
        };
        if let Some(c) = candidate {
            if c.contains("::super::") {
                return self.resolve(
                    &c[..c.find("::super::").unwrap()],
                    &c[c.find("::super::").unwrap() + 2..],
                    seen,
                );
            }
            self.known(&c, &mut out);
            if out.is_empty() {
                let mut prefix = c.as_str();
                while let Some((parent, _)) = prefix.rsplit_once("::") {
                    if self.modules.contains_key(parent) {
                        out.extend(self.resolve(parent, &c[parent.len() + 2..], seen));
                        break;
                    }
                    prefix = parent;
                }
            }
            return out;
        }
        self.known(&join(module, p), &mut out);
        if !tail.is_empty() && self.modules.contains_key(&join(module, head)) {
            out.extend(self.resolve(&join(module, head), tail, seen));
        }
        for import in self
            .imports
            .iter()
            .filter(|i| i.module == module && (i.alias == head || i.alias == "*"))
        {
            let expanded = if import.alias == "*" {
                join(&import.path, p)
            } else {
                join(&import.path, tail)
            };
            out.extend(self.resolve(module, &expanded, seen));
        }
        if self
            .packages
            .iter()
            .any(|pkg| pkg.name == parts[0] && pkg.library_name == head)
        {
            out.extend(self.resolve(&format!("{}::lib", parts[0]), tail, seen));
        }
        if let Some(package) = self.packages.iter().find(|p| p.name == parts[0])
            && let Some(dep) = package.dependencies.iter().find(|d| d.alias == head)
        {
            out.extend(self.resolve(&format!("{}::lib", dep.package), tail, seen));
        }
        out
    }
    fn known(&self, id: &str, out: &mut BTreeSet<String>) {
        let mut candidate = id;
        loop {
            if self.items.contains_key(candidate)
                || (candidate == id && self.modules.contains_key(candidate))
            {
                out.insert(candidate.into());
                return;
            }
            let Some((parent, _)) = candidate.rsplit_once("::") else {
                return;
            };
            if !parent.contains("::") {
                return;
            }
            candidate = parent;
        }
    }
    fn exact_type(&self, module: &str, p: &str) -> BTreeSet<String> {
        self.resolve(module, p, &mut BTreeSet::new())
            .into_iter()
            .filter(|id| self.items.contains_key(id))
            .collect()
    }
    fn external(&self, module: &str, p: &str) -> Option<String> {
        let (head, tail) = p.split_once("::").unwrap_or((p, ""));
        let expanded = self
            .imports
            .iter()
            .find(|i| i.module == module && i.alias == head)
            .map(|i| {
                if tail.is_empty() {
                    i.path.clone()
                } else {
                    format!("{}::{tail}", i.path)
                }
            })
            .unwrap_or_else(|| p.into());
        let root = expanded.split("::").next().unwrap_or("");
        let known = ["std", "core", "alloc"].contains(&root)
            || self
                .packages
                .iter()
                .find(|pkg| module.starts_with(&format!("{}::", pkg.name)))
                .is_some_and(|pkg| pkg.dependencies.iter().any(|d| d.alias == root));
        known.then_some(expanded)
    }
    fn finish(&mut self) {
        for imp in self.implementations.clone() {
            let targets = self.exact_type(&imp.module, &imp.path);
            if targets.len() != 1 {
                self.diagnostic(
                    "impl-resolution",
                    &imp.module,
                    format!("cannot uniquely resolve impl {}", imp.path),
                    imp.at.clone(),
                );
                continue;
            }
            let id = targets.first().unwrap().clone();
            self.items.get_mut(&id).unwrap().methods.extend(imp.methods);
            if let Some(tr) = imp.trait_path {
                let ts = self.exact_type(&imp.module, &tr);
                for to in ts {
                    self.edges.insert(Edge {
                        from: id.clone(),
                        to,
                        kind: "realization".into(),
                        label: "implements".into(),
                        at: imp.at.clone(),
                    });
                }
            }
        }
        for item in self.items.values_mut() {
            item.methods.sort_by(|a, b| a.text.cmp(&b.text));
            item.methods.dedup_by(|a, b| a.text == b.text);
        }
        for item in self.items.values().cloned().collect::<Vec<_>>() {
            for field in &item.fields {
                for p in &field.refs {
                    if item.generics.contains(p) || p == "Self" {
                        continue;
                    }
                    let resolved = self.exact_type(&item.module, p);
                    if resolved.len() > 1 {
                        self.diagnostic(
                            "ambiguous-type",
                            &item.id,
                            format!("ambiguous type {p}"),
                            field.at.clone(),
                        );
                    } else if let Some(to) = resolved.first() {
                        self.edges.insert(Edge {
                            from: item.id.clone(),
                            to: to.clone(),
                            kind: "association".into(),
                            label: field.name.clone(),
                            at: field.at.clone(),
                        });
                    } else if !prelude(p) {
                        let external = self.external(&item.module, p);
                        if let Some(external) = external {
                            self.edges.insert(Edge {
                                from: item.id.clone(),
                                to: format!("external::{external}"),
                                kind: "association".into(),
                                label: field.name.clone(),
                                at: field.at.clone(),
                            });
                        } else {
                            self.diagnostic(
                                "unresolved-type",
                                &item.id,
                                format!("unresolved local type {p}"),
                                field.at.clone(),
                            );
                        }
                    }
                }
            }
        }
        let mut references = self.references.clone();
        references.extend(self.imports.iter().map(|i| Reference {
            module: i.module.clone(),
            path: i.path.clone(),
            at: i.at.clone(),
            kind: "import".into(),
        }));
        for r in references {
            let resolved = self.resolve(&r.module, &r.path, &mut BTreeSet::new());
            if resolved.len() > 1 {
                self.diagnostic(
                    "ambiguous-path",
                    &r.module,
                    format!("ambiguous path {}", r.path),
                    r.at.clone(),
                );
                continue;
            }
            if let Some(id) = resolved.first() {
                let to = self
                    .items
                    .get(id)
                    .map(|i| i.module.clone())
                    .unwrap_or_else(|| id.clone());
                if to != r.module {
                    self.edges.insert(Edge {
                        from: r.module.clone(),
                        to,
                        kind: r.kind.clone(),
                        label: r.kind,
                        at: r.at,
                    });
                }
            } else if let Some(external) = self.external(&r.module, &r.path) {
                self.edges.insert(Edge {
                    from: r.module.clone(),
                    to: format!("external::{}", external.split("::").next().unwrap()),
                    kind: r.kind.clone(),
                    label: r.kind,
                    at: r.at,
                });
            } else if !prelude(r.path.split("::").next().unwrap_or(""))
                && !self.items.values().any(|i| {
                    i.module == r.module
                        && i.generics
                            .iter()
                            .any(|g| r.path.starts_with(&format!("{g}::")))
                })
            {
                self.diagnostic(
                    "unresolved-path",
                    &r.module,
                    format!("unresolved path {}", r.path),
                    r.at,
                );
            }
        }
    }
}
fn prelude(p: &str) -> bool {
    [
        "bool", "char", "str", "String", "Vec", "Option", "Result", "Box", "Self", "u8", "u16",
        "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64",
    ]
    .contains(&p)
}
fn use_tree(tree: &syn::UseTree, mut prefix: Vec<String>, out: &mut Vec<(String, String)>) {
    match tree {
        syn::UseTree::Path(p) => {
            prefix.push(name(&p.ident));
            use_tree(&p.tree, prefix, out)
        }
        syn::UseTree::Name(n) => {
            let alias = if n.ident == "self" {
                prefix.last().cloned().unwrap_or_default()
            } else {
                name(&n.ident)
            };
            if n.ident != "self" {
                prefix.push(name(&n.ident));
            }
            out.push((alias, prefix.join("::")))
        }
        syn::UseTree::Rename(n) => {
            prefix.push(name(&n.ident));
            out.push((name(&n.rename), prefix.join("::")))
        }
        syn::UseTree::Glob(_) => out.push(("*".into(), prefix.join("::"))),
        syn::UseTree::Group(g) => {
            for t in &g.items {
                use_tree(t, prefix.clone(), out)
            }
        }
    }
}

/// Read only configured manifests and their source directories, without running Cargo.
pub fn read_files(root: &Path, config: &Config) -> Result<Files, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let mut files = Files::new();
    fn read(root: &Path, rel: &str, config: &Config, files: &mut Files) -> Result<(), String> {
        if files.contains_key(rel) {
            return Ok(());
        }
        let path = root.join(rel);
        let real = path.canonicalize().map_err(|e| format!("{rel}: {e}"))?;
        if !real.starts_with(root) {
            return Err(format!("source escapes root: {rel}"));
        }
        let remaining = config
            .max_bytes
            .saturating_sub(files.values().map(String::len).sum::<usize>());
        let file = std::fs::File::open(&real).map_err(|e| format!("{rel}: {e}"))?;
        if files.len() >= config.max_files
            || file.metadata().map_err(|e| e.to_string())?.len() > remaining as u64
        {
            return Err("source exceeds configured limits".into());
        }
        let mut content = String::new();
        file.take(remaining as u64 + 1)
            .read_to_string(&mut content)
            .map_err(|e| format!("{rel}: {e}"))?;
        if content.len() > remaining {
            return Err("source exceeds configured limits".into());
        }
        files.insert(rel.into(), content);
        Ok(())
    }
    fn walk(root: &Path, dir: &Path, config: &Config, files: &mut Files) -> Result<(), String> {
        for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
            let e = entry.map_err(|e| e.to_string())?;
            let kind = e.file_type().map_err(|e| e.to_string())?;
            if kind.is_symlink() {
                return Err(format!(
                    "source symlink must be resolved explicitly: {}",
                    e.path().display()
                ));
            }
            if kind.is_dir() {
                walk(root, &e.path(), config, files)?;
            } else if e.path().extension().is_some_and(|x| x == "rs") {
                read(
                    root,
                    &normalized(e.path().strip_prefix(root).unwrap())?,
                    config,
                    files,
                )?;
            }
        }
        Ok(())
    }
    if root.join("Cargo.toml").is_file() {
        read(&root, "Cargo.toml", config, &mut files)?;
    }
    for manifest in &config.manifests {
        read(&root, manifest, config, &mut files)?;
        let dir = root.join(Path::new(manifest).parent().unwrap());
        if dir.join("src").is_dir() {
            walk(&root, &dir.join("src"), config, &mut files)?;
        }
        let t: toml::Value =
            toml::from_str(&files[manifest]).map_err(|e| format!("{manifest}: {e}"))?;
        let mut entries = Vec::new();
        if let Some(p) = t
            .get("lib")
            .and_then(|x| x.get("path"))
            .and_then(|x| x.as_str())
        {
            entries.push(p);
        }
        for b in t
            .get("bin")
            .and_then(|x| x.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(p) = b.get("path").and_then(|x| x.as_str()) {
                entries.push(p);
            }
        }
        for entry in entries {
            let rel = normalized(&Path::new(manifest).parent().unwrap().join(entry))?;
            read(&root, &rel, config, &mut files)?;
        }
    }
    // Detect concurrent changes to any acquired byte stream before returning it.
    for (rel, content) in &files {
        if std::fs::read(root.join(rel)).map_err(|e| e.to_string())? != content.as_bytes() {
            return Err(format!("source changed during acquisition: {rel}"));
        }
    }
    Ok(files)
}
