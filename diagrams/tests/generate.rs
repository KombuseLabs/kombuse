use diagrams::generate::{Config, Files, Project, analyze, render};
use std::path::Path;
fn config() -> Config {
    toml::from_str(
        r#"
schema = "diagrams-config/1"
root = "."
manifests = ["demo/Cargo.toml"]
targets = ["lib", "bin:demo"]
output_root = "architecture"
[[views]]
id = "types"
kind = "types"
select = ["demo::lib::a::*", "demo::lib::b::*", "demo::lib::Holder"]
visibility = "all"
methods = true
output = "types.md"
[[views]]
id = "modules"
kind = "modules"
select = ["demo::lib*", "demo::bin:demo*"]
output = "modules.md"
"#,
    )
    .unwrap()
}
fn files() -> Files {
    Files::from([
    ("demo/Cargo.toml".into(),"[package]\nname='demo'\nversion='0.1.0'\n".into()),
    ("demo/src/lib.rs".into(),r#"
pub mod a;
pub mod b { pub struct Same; }
pub mod api { pub use super::a::Same as Renamed; }
use api::Renamed;
pub struct Holder { pub one: Renamed, pub other: Option<b::Same> }
impl Holder { pub async fn go(&mut self, x: a::Same) -> b::Same { b::Same } }
#[cfg(test)] mod tests { include!("must_not_be_read.rs"); }
"#.into()),
    ("demo/src/a.rs".into(),"pub struct Same { pub x: u32 } pub enum Kind { One, Many(Vec<Same>) } impl Kind { pub fn count(&self) -> usize { 1 } }".into()),
    ("demo/src/main.rs".into(),"use demo::Holder; fn main() { let _: Option<Holder> = None; }".into()),
])
}
#[test]
fn qualified_identities_reexports_and_both_targets() {
    let c = config();
    let m = analyze(&c, &files()).unwrap();
    assert!(m.diagnostics.is_empty(), "{:?}", m.diagnostics);
    assert!(m.modules.contains_key("demo::bin:demo"));
    assert!(!m.modules.keys().any(|m| m.ends_with("::tests")));
    assert!(m.items.contains_key("demo::lib::a::Same"));
    assert!(m.items.contains_key("demo::lib::b::Same"));
    assert!(m.edges.iter().any(|e| e.from == "demo::lib::Holder"
        && e.to == "demo::lib::a::Same"
        && e.label == "one"));
    assert!(
        m.edges
            .iter()
            .any(|e| e.from == "demo::lib::Holder" && e.to == "demo::lib::b::Same")
    );
    assert!(
        m.edges
            .iter()
            .any(|e| e.from == "demo::bin:demo" && e.to == "demo::lib")
    );
    let v = render(&c, &c.views[0], &m, "diagrams.toml").unwrap();
    assert!(v.mermaid.contains("async fn go"));
    assert!(v.mermaid.contains("fn count"));
}
#[test]
fn declarations_change_views_but_comments_and_method_bodies_do_not() {
    let c = config();
    let mut f = files();
    let initial = render(&c, &c.views[0], &analyze(&c, &f).unwrap(), "diagrams.toml").unwrap();
    let old_digest = analyze(&c, &f).unwrap().source_digest;
    f.get_mut("demo/src/a.rs")
        .unwrap()
        .push_str("\n// no structure change\n");
    *f.get_mut("demo/src/a.rs").unwrap() = f["demo/src/a.rs"].replace("{ 1 }", "{ 2 }");
    let m = analyze(&c, &f).unwrap();
    assert_ne!(old_digest, m.source_digest);
    assert_eq!(
        initial.markdown,
        render(&c, &c.views[0], &m, "diagrams.toml")
            .unwrap()
            .markdown
    );
    *f.get_mut("demo/src/a.rs").unwrap() = f["demo/src/a.rs"].replace("x: u32", "x: u64");
    assert_ne!(
        initial.markdown,
        render(&c, &c.views[0], &analyze(&c, &f).unwrap(), "diagrams.toml")
            .unwrap()
            .markdown
    );
}
#[test]
fn missing_modules_bad_syntax_and_empty_selection_never_pass() {
    let c = config();
    let mut f = files();
    f.remove("demo/src/a.rs");
    assert!(analyze(&c, &f).unwrap_err().contains("missing module"));
    let mut f = files();
    f.insert("demo/src/a.rs".into(), "pub struct {".into());
    assert!(analyze(&c, &f).is_err());
    let mut v = c.views[0].clone();
    v.select = vec!["demo::lib::missing::*".into()];
    assert!(
        render(&c, &v, &analyze(&c, &files()).unwrap(), "diagrams.toml")
            .unwrap_err()
            .contains("matches nothing")
    );
}
#[test]
fn ambiguous_globs_are_a_gap_and_acknowledgements_are_exact() {
    let mut c = config();
    let mut f = files();
    f.get_mut("demo/src/lib.rs").unwrap().push_str("\nmod ambiguous { use crate::a::*; use crate::b::*; pub struct Both { pub value: Same } }\n");
    c.views[0].select = vec!["demo::lib::ambiguous::*".into()];
    let m = analyze(&c, &f).unwrap();
    let v = render(&c, &c.views[0], &m, "diagrams.toml").unwrap();
    assert!(
        v.unacknowledged.iter().any(|d| d.code == "ambiguous-type"),
        "{:?}",
        v.diagnostics
    );
    let d = v.unacknowledged[0].clone();
    c.acknowledge.push(diagrams::generate::Acknowledgement {
        code: d.code,
        scope: d.scope,
        message: d.message,
        reason: "Synthetic ambiguity fixture".into(),
    });
    assert!(
        render(&c, &c.views[0], &m, "diagrams.toml")
            .unwrap()
            .unacknowledged
            .is_empty()
    );
    c.acknowledge[0].message.push('!');
    assert!(
        !render(&c, &c.views[0], &m, "diagrams.toml")
            .unwrap()
            .unacknowledged
            .is_empty()
    );
}
#[test]
fn conditions_and_unsupported_items_are_visible() {
    let mut c = config();
    let mut f = files();
    f.get_mut("demo/src/lib.rs")
        .unwrap()
        .push_str("\n#[cfg(feature=\"extra\")] pub struct Extra;\ninclude!(\"generated.rs\");\n");
    c.views[0].select = vec!["demo::lib::*".into()];
    let v = render(&c, &c.views[0], &analyze(&c, &f).unwrap(), "diagrams.toml").unwrap();
    assert!(v.markdown.contains("Conditional item"));
    assert!(v.unacknowledged.iter().any(|d| d.code == "macro-items"));
}
#[test]
fn manifests_preserve_alias_inheritance_and_dependency_kinds() {
    let mut c = config();
    c.views[0].kind = "packages".into();
    c.views[0].select = vec!["demo".into()];
    c.views[0].external = "boundary".into();
    c.views[0].dependencies = vec!["normal".into(), "build".into()];
    let mut f = files();
    f.insert(
        "Cargo.toml".into(),
        "[workspace.dependencies]\nrenamed={package='real',path='real'}\n".into(),
    );
    f.get_mut("demo/Cargo.toml").unwrap().push_str("[dependencies]\nrenamed={workspace=true,optional=true}\n[target.'cfg(unix)'.build-dependencies]\nbuild={path='../build'}\n[dev-dependencies]\nignored={path='../ignored'}\n");
    let v = render(&c, &c.views[0], &analyze(&c, &f).unwrap(), "diagrams.toml").unwrap();
    assert!(v.nodes.contains(&"real".into()));
    assert!(v.nodes.contains(&"build".into()));
    assert!(!v.nodes.contains(&"ignored".into()));
    assert!(v.mermaid.contains("cfg(unix)"));
    assert!(v.mermaid.contains("optional"));
}
fn project(root: &Path) -> std::path::PathBuf {
    for (p, s) in files() {
        let p = root.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }
    let p = root.join("diagrams.toml");
    std::fs::write(
        &p,
        r#"
schema="diagrams-config/1"
root="."
manifests=["demo/Cargo.toml"]
targets=["lib","bin:demo"]
output_root="architecture"
[[views]]
id="types"
kind="types"
select=["demo::lib::a::*"]
output="types.md"
"#,
    )
    .unwrap();
    p
}
#[test]
fn disk_check_is_read_only_and_generated_headers_check_against_source() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = project(temp.path());
    let p = Project::load(&cfg).unwrap();
    let v = p.views(None).unwrap();
    assert_eq!(p.check(&v).unwrap().len(), 1);
    assert!(!temp.path().join("architecture").exists());
    p.write(&v).unwrap();
    assert!(p.check(&v).unwrap().is_empty());
    let checker = diagrams::check::Checker::new(temp.path());
    assert!(
        checker
            .check_file(Path::new("architecture/types.md"))
            .is_empty()
    );
    let page = temp.path().join("architecture/types.md");
    std::fs::write(&page, "tampered").unwrap();
    assert_eq!(p.check(&v).unwrap().len(), 1);
    assert_eq!(std::fs::read_to_string(&page).unwrap(), "tampered");
}
#[test]
fn limits_invalid_options_and_escaping_paths_fail() {
    let mut c = config();
    c.max_bytes = 1;
    assert!(analyze(&c, &files()).is_err());
    let mut c = config();
    c.views[0].max_nodes = 1;
    let m = analyze(&c, &files()).unwrap();
    assert!(render(&c, &c.views[0], &m, "diagrams.toml").is_err());
    c.output_root = "../escape".into();
    assert!(c.validate().is_err());
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let cfg = project(temp.path());
    std::os::unix::fs::symlink(outside.path(), temp.path().join("architecture")).unwrap();
    let p = Project::load(&cfg).unwrap();
    assert!(p.write(&p.views(None).unwrap()).is_err());
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn unresolved_types_conditions_generics_and_trait_realizations_remain_evidence() {
    let mut c = config();
    let mut f = files();
    f.get_mut("demo/src/lib.rs").unwrap().push_str(
        r#"
pub trait Contract { fn run(&self, input: a::Same) -> b::Same; }
impl Contract for Holder { fn run(&self, input: a::Same) -> b::Same { todo!() } }
pub struct Conditional<T: Clone> where T: Send {
    #[cfg(unix)] pub item: T,
    pub unknown: MissingType,
}
#[cfg(unix)] impl<T: Clone + Send> Conditional<T> { pub fn new(item: T) -> Self { todo!() } }
"#,
    );
    c.views[0].select = vec![
        "demo::lib::Conditional".into(),
        "demo::lib::Contract".into(),
        "demo::lib::Holder".into(),
    ];
    let m = analyze(&c, &f).unwrap();
    let conditional = &m.items["demo::lib::Conditional"];
    assert!(conditional.fields[0].cfg[0].contains("unix"));
    assert!(conditional.methods[0].cfg[0].contains("unix"));
    assert!(conditional.declaration.contains("Clone"));
    assert!(conditional.declaration.contains("Send"));
    assert!(m.edges.iter().any(|e| e.kind == "realization"
        && e.from == "demo::lib::Holder"
        && e.to == "demo::lib::Contract"));
    let view = render(&c, &c.views[0], &m, "diagrams.toml").unwrap();
    assert!(
        view.unacknowledged
            .iter()
            .any(|d| d.code == "unresolved-type" && d.message.contains("MissingType"))
    );
    assert!(view.markdown.contains("Clone"));
    c.views[0].select = vec!["Ä".into()];
    assert!(c.validate().is_ok(), "Unicode selectors must not panic");
}

#[test]
#[cfg(feature = "cli")]
fn cli_is_read_only_by_default_and_distinguishes_stale_and_invalid_inputs() {
    use std::process::Command;
    let dir = tempfile::tempdir().unwrap();
    let config = project(dir.path());
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_diagrams"))
            .args(args)
            .arg("--config")
            .arg(&config)
            .output()
            .unwrap()
    };
    let stdout = run(&["generate", "--view", "types", "--format", "json"]);
    assert!(
        stdout.status.success(),
        "{}",
        String::from_utf8_lossy(&stdout.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&stdout.stdout).unwrap();
    assert_eq!(json["view"]["schema"], "diagrams-result/1");
    assert!(!dir.path().join("architecture").exists());
    assert_eq!(run(&["check"]).status.code(), Some(1));
    assert!(!dir.path().join("architecture").exists());
    assert!(run(&["generate", "--write"]).status.success());
    assert!(run(&["check"]).status.success());
    let output = dir.path().join("architecture/types.md");
    std::fs::write(&output, "tampered").unwrap();
    assert_eq!(run(&["check"]).status.code(), Some(1));
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "tampered");
    assert_eq!(
        run(&["generate", "--view", "missing"]).status.code(),
        Some(2)
    );
}

#[test]
fn binary_library_names_local_imports_and_external_boundaries_resolve() {
    let mut c = config();
    let mut f = files();
    f.get_mut("demo/Cargo.toml")
        .unwrap()
        .push_str("[lib]\nname='custom_lib'\n");
    f.get_mut("demo/src/lib.rs")
        .unwrap()
        .push_str("pub use a::Same as Exported; pub const LIMIT: usize = 1;");
    f.insert("demo/src/main.rs".into(), "fn main() { use custom_lib::Exported as Local; let _ = Local::new(); let _ = custom_lib::LIMIT; std::mem::drop(0); }".into());
    c.views[1].external = "boundary".into();
    let m = analyze(&c, &f).unwrap();
    assert!(m.diagnostics.is_empty(), "{:?}", m.diagnostics);
    assert_eq!(
        m.files["demo/src/main.rs"].bytes,
        f["demo/src/main.rs"].len()
    );
    let view = render(&c, &c.views[1], &m, "diagrams.toml").unwrap();
    assert!(
        view.edges
            .iter()
            .any(|e| e.from == "demo::bin:demo" && e.to == "demo::lib::a")
    );
    assert!(view.nodes.contains(&"external::std".into()));
    f.get_mut("demo/src/main.rs")
        .unwrap()
        .push_str("fn missing() { unknown::call(); }");
    let m = analyze(&c, &f).unwrap();
    assert!(
        m.diagnostics
            .iter()
            .any(|d| d.code == "unresolved-path" && d.severity == "error")
    );
}
