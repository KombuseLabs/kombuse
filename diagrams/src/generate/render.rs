use super::config::{Config, View, matches};
use super::source::{Diagnostic, Edge, Model, hash};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// One regenerated view with its analysis evidence.
#[derive(Clone, Debug, Serialize)]
pub struct ResultView {
    pub schema: String,
    pub generator_version: String,
    pub view: String,
    pub source_digest: String,
    pub config_digest: String,
    pub nodes: Vec<String>,
    pub edges: Vec<Edge>,
    pub diagnostics: Vec<Diagnostic>,
    pub unacknowledged: Vec<Diagnostic>,
    pub mermaid: String,
    pub markdown: String,
}
fn id(s: &str) -> String {
    format!("n{}", &hash(s.as_bytes())[..24])
}
fn label(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', " ")
        .replace('`', "&#96;")
}
fn member(s: &str) -> String {
    s.replace(['<', '>'], "~")
        .replace('{', "(")
        .replace('}', ")")
        .replace('"', "'")
        .replace('\n', " ")
}

pub fn render(
    config: &Config,
    view: &View,
    model: &Model,
    config_name: &str,
) -> Result<ResultView, String> {
    let candidates: Vec<String> = match view.kind.as_str() {
        "modules" => model.modules.keys().cloned().collect(),
        "types" => model
            .items
            .values()
            .filter(|i| {
                ["struct", "enum", "trait", "alias"].contains(&i.kind.as_str())
                    && (view.visibility == "all" || i.public)
            })
            .map(|i| i.id.clone())
            .collect(),
        "packages" => model.packages.iter().map(|p| p.name.clone()).collect(),
        _ => return Err("unknown view kind".into()),
    };
    for selector in &view.select {
        if !candidates.iter().any(|n| matches(selector, n)) {
            return Err(format!(
                "view {}: selector {selector} matches nothing",
                view.id
            ));
        }
    }
    let selected: BTreeSet<_> = candidates
        .into_iter()
        .filter(|n| view.select.iter().any(|s| matches(s, n)))
        .collect();
    let mut nodes = selected.clone();
    let mut edges = Vec::new();
    if view.kind == "packages" {
        for package in &model.packages {
            if !selected.contains(&package.name) {
                continue;
            }
            for dep in &package.dependencies {
                if !view.dependencies.contains(&dep.kind) {
                    continue;
                }
                if selected.contains(&dep.package) || view.external == "boundary" && dep.local {
                    nodes.insert(dep.package.clone());
                    edges.push(Edge {
                        from: package.name.clone(),
                        to: dep.package.clone(),
                        kind: dep.kind.clone(),
                        label: format!(
                            "{}{}{}",
                            dep.kind,
                            if dep.optional { " optional" } else { "" },
                            dep.condition
                                .as_ref()
                                .map(|c| format!(" [{c}]"))
                                .unwrap_or_default()
                        ),
                        at: super::source::Location {
                            path: package.manifest.clone(),
                            line: 1,
                        },
                    });
                }
            }
        }
    } else {
        for e in &model.edges {
            let proper = if view.kind == "types" {
                e.kind == "association" || e.kind == "realization"
            } else {
                e.kind == "import" || e.kind == "reference"
            };
            if !proper || !selected.contains(&e.from) {
                continue;
            }
            if view.kind == "types"
                && view.visibility == "public"
                && e.kind == "association"
                && model
                    .items
                    .get(&e.from)
                    .is_some_and(|i| i.fields.iter().any(|f| f.name == e.label && !f.public))
            {
                continue;
            }
            if selected.contains(&e.to) || view.external == "boundary" {
                nodes.insert(e.to.clone());
                edges.push(e.clone());
            }
        }
    }
    if nodes.len() > view.max_nodes {
        return Err(format!(
            "view {} has {} nodes (limit {}); split the view",
            view.id,
            nodes.len(),
            view.max_nodes
        ));
    }
    let mut ids = BTreeSet::new();
    for n in &nodes {
        if !ids.insert(id(n)) {
            return Err("node ID collision".into());
        }
    }
    let diagnostics: Vec<_> = model
        .diagnostics
        .iter()
        .filter(|d| {
            selected.iter().any(|n| {
                d.scope == *n
                    || d.scope.starts_with(&format!("{n}::"))
                    || n.starts_with(&format!("{}::", d.scope))
            })
        })
        .cloned()
        .collect();
    let unacknowledged = diagnostics
        .iter()
        .filter(|d| {
            !config
                .acknowledge
                .iter()
                .any(|a| a.code == d.code && a.scope == d.scope && a.message == d.message)
        })
        .cloned()
        .collect();
    let mut m = format!(
        "%% generated by diagrams config={} view={}; do not edit\n",
        config_name, view.id
    );
    if view.kind == "types" {
        m.push_str(&format!("classDiagram\n    direction {}\n", view.direction));
        for n in &nodes {
            let node = id(n);
            m.push_str(&format!(
                "    class {node}[\"{}\"]\n",
                label(n.strip_prefix("external::").unwrap_or(n))
            ));
            m.push_str(&format!("    class {node} {{\n"));
            if !selected.contains(n) {
                m.push_str("        <<boundary>>\n");
            } else if let Some(item) = model.items.get(n) {
                let stereotype = match item.kind.as_str() {
                    "enum" => "enumeration",
                    "trait" => "trait",
                    "alias" => "alias",
                    _ => "struct",
                };
                m.push_str(&format!("        <<{stereotype}>>\n"));
                for f in &item.fields {
                    if f.public || view.visibility == "all" {
                        m.push_str(&format!(
                            "        {}{}\n",
                            if f.public { "+" } else { "-" },
                            member(&f.text)
                        ));
                    }
                }
                if view.methods {
                    for f in &item.methods {
                        if f.public || view.visibility == "all" {
                            m.push_str(&format!(
                                "        {}{}\n",
                                if f.public { "+" } else { "-" },
                                member(&f.text)
                            ));
                        }
                    }
                }
            }
            m.push_str("    }\n");
        }
    } else {
        m.push_str(&format!("flowchart {}\n", view.direction));
        for n in &nodes {
            m.push_str(&format!(
                "    {}[\"{}{}\"]\n",
                id(n),
                label(n),
                if selected.contains(n) {
                    ""
                } else {
                    " (boundary)"
                }
            ));
        }
    }
    let mut rendered = BTreeSet::new();
    let mut module_edges: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    if view.kind == "modules" {
        for e in &edges {
            module_edges
                .entry((&e.from, &e.to))
                .or_default()
                .insert(&e.kind);
        }
        for ((from, to), kinds) in module_edges {
            rendered.insert(format!(
                "    {} -->|\"{}\"| {}\n",
                id(from),
                kinds.into_iter().collect::<Vec<_>>().join(", "),
                id(to)
            ));
        }
    }

    for e in edges.iter().filter(|_| view.kind != "modules") {
        let arrow = if e.kind == "realization" {
            "..|>"
        } else {
            "-->"
        };
        let line = if view.kind == "types" {
            format!(
                "    {} {arrow} {} : {}\n",
                id(&e.from),
                id(&e.to),
                label(&e.label)
            )
        } else {
            format!(
                "    {} -->|\"{}\"| {}\n",
                id(&e.from),
                label(&e.label),
                id(&e.to)
            )
        };
        rendered.insert(line);
    }
    for line in rendered {
        m.push_str(&line);
    }
    let legend = match view.kind.as_str() {
        "types" => {
            "Arrows show field or variant references; dashed realization arrows show explicit trait implementations. Boundary nodes are outside the selected types. These are syntax relationships, not ownership or execution order."
        }
        "modules" => {
            "Arrows show syntactically resolved imports or qualified references. They do not show runtime order or dynamic dispatch."
        }
        _ => {
            "Arrows show declared package dependencies. Boundary nodes are direct local dependencies outside the source selection."
        }
    };
    let mut markdown = format!(
        "# {}\n\nGenerated by `diagrams` {} from `{config_name}`, view `{}`. Do not edit this file.\n\n{legend}\n\n```mermaid\n{m}```\n\n## Scope\n\nSelected: {}. Visibility (types and members): `{}`. Methods: `{}`. External references: `{}`.\n\nSyntax mode excludes test-only items, macro-generated items and derived implementations. Other cfg predicates are retained, not evaluated. Source locations and full declarations are available with `--format json`.\n",
        view.id,
        env!("CARGO_PKG_VERSION"),
        view.id,
        view.select
            .iter()
            .map(|s| format!("`{s}`"))
            .collect::<Vec<_>>()
            .join(", "),
        view.visibility,
        view.methods,
        view.external
    );
    if view.kind == "types" {
        markdown.push_str("\n<details>\n<summary>Declarations and conditions</summary>\n\n");
        for n in &selected {
            if let Some(item) = model.items.get(n) {
                markdown.push_str(&format!("- `{n}`: `{}`\n", item.declaration));
                for f in item.fields.iter().chain(&item.methods) {
                    if !f.cfg.is_empty() {
                        markdown.push_str(&format!("  - `{}`: `{}`\n", f.name, f.cfg.join("; ")));
                    }
                }
            }
        }
        markdown.push_str("\n</details>\n");
    }
    let conditional: BTreeMap<_, _> = model
        .items
        .values()
        .filter(|i| selected.contains(&i.id) && !i.cfg.is_empty())
        .map(|i| (&i.id, &i.cfg))
        .collect();
    for (n, cfg) in conditional {
        markdown.push_str(&format!(
            "\nConditional item `{n}`: `{}`.\n",
            cfg.join("; ")
        ));
    }
    if diagnostics.is_empty() {
        markdown.push_str("\nNo additional coverage gaps in the selected scope.\n");
    } else {
        markdown.push_str("\n## Coverage gaps\n\n");
        for d in &diagnostics {
            let ack = config
                .acknowledge
                .iter()
                .find(|a| a.code == d.code && a.scope == d.scope && a.message == d.message)
                .map(|a| a.reason.as_str())
                .unwrap_or("UNACKNOWLEDGED");
            markdown.push_str(&format!(
                "- `{}` in `{}`: {}. {}\n",
                d.code, d.scope, d.message, ack
            ));
        }
    }
    Ok(ResultView {
        schema: "diagrams-result/1".into(),
        generator_version: env!("CARGO_PKG_VERSION").into(),
        view: view.id.clone(),
        source_digest: model.source_digest.clone(),
        config_digest: hash(&serde_json::to_vec(config).map_err(|e| e.to_string())?),
        nodes: nodes.into_iter().collect(),
        edges,
        diagnostics,
        unacknowledged,
        mermaid: m,
        markdown,
    })
}
