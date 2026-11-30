//! The choice of one definition for a project, and the built-in fallback;
//! synthetic files only.
use room::definition::{
    FALLBACK, Resolver, Roots, Stack, StackDetection, Status, Why, builtin, choose, choose_auto,
    choose_for_project, detect_stack, stack_fallback,
};
mod support;
use std::fs;
use support::TestDir;

const IMAGE: &str =
    "sample@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Fixture {
    dir: TestDir,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = TestDir::new("choose");
        fs::create_dir(dir.path().join("project")).unwrap();
        builtin::install(&dir.join("builtin")).unwrap();
        Fixture { dir }
    }
    fn write(&self, path: &str, text: &str) {
        let p = self.dir.join("project").join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    fn valid(&self, path: &str) {
        self.write(path, &format!(r#"{{"image":"{IMAGE}"}}"#));
    }
    fn choose(&self) -> Result<room::definition::Choice, room::definition::Diagnostic> {
        let resolver = Resolver::new(Roots {
            project: self.dir.join("project"),
            global: None,
            builtin: Some(self.dir.join("builtin")),
        });
        choose(&resolver.list(), FALLBACK)
    }
}

#[test]
fn the_built_in_default_is_valid_and_installs_idempotently() {
    let f = Fixture::new();
    let resolver = Resolver::new(Roots {
        project: f.dir.join("project"),
        global: None,
        builtin: Some(f.dir.join("builtin")),
    });
    let resolved = resolver.inspect(FALLBACK).unwrap();
    assert!(
        resolved
            .plan
            .image
            .starts_with("buildpack-deps:bookworm@sha256:")
    );
    let entry = resolver.list().entries;
    assert_eq!(entry[0].status, Status::Valid);
    // Again, and over an older text: the same file, whole.
    builtin::install(&f.dir.join("builtin")).unwrap();
    fs::write(f.dir.join("builtin/default/devcontainer.json"), "{}").unwrap();
    builtin::install(&f.dir.join("builtin")).unwrap();
    assert_eq!(
        fs::read_to_string(f.dir.join("builtin/default/devcontainer.json")).unwrap(),
        builtin::DEFAULT
    );
}

#[test]
fn a_project_without_a_definition_gets_the_fallback() {
    let choice = Fixture::new().choose().unwrap();
    assert_eq!(
        (choice.reference.as_str(), choice.why),
        (FALLBACK, Why::NoDefinition)
    );
    assert!(choice.skipped.is_empty());
    assert!(choice.to_string().contains("has no definition"));
}

#[test]
fn the_standard_locations_come_first_in_their_order() {
    let f = Fixture::new();
    f.valid(".devcontainer.json");
    f.valid(".devcontainer/other/devcontainer.json");
    assert_eq!(f.choose().unwrap().reference, "project:.devcontainer.json");
    f.valid(".devcontainer/devcontainer.json");
    let choice = f.choose().unwrap();
    assert_eq!(
        (choice.reference.as_str(), choice.why),
        ("project:.devcontainer/devcontainer.json", Why::Project)
    );
}

#[test]
fn one_named_definition_is_taken_and_several_are_refused() {
    let f = Fixture::new();
    f.valid(".devcontainer/rust/devcontainer.json");
    assert_eq!(
        f.choose().unwrap().reference,
        "project:.devcontainer/rust/devcontainer.json"
    );
    f.valid(".devcontainer/node/devcontainer.json");
    let err = f.choose().unwrap_err();
    assert_eq!(err.code, "ambiguous");
    assert!(err.message.contains("node") && err.message.contains("rust"));
}

#[test]
fn unsupported_and_invalid_definitions_are_skipped_with_their_errors() {
    let f = Fixture::new();
    // The most common thing room does not support: a Dockerfile build.
    f.write(
        ".devcontainer/devcontainer.json",
        r#"{"build":{"dockerfile":"Dockerfile"}}"#,
    );
    f.write(".devcontainer.json", "{ not json");
    let choice = f.choose().unwrap();
    assert_eq!(
        (choice.reference.as_str(), choice.why),
        (FALLBACK, Why::Unsupported)
    );
    let codes: Vec<_> = choice.skipped.iter().map(|d| d.code).collect();
    assert_eq!(codes.len(), 2, "{codes:?}");
    assert!(codes.contains(&"syntax"), "{codes:?}");
    let text = choice.to_string();
    assert!(
        text.contains("supports none") && text.contains("skipped"),
        "{text}"
    );
    // A valid one beside an invalid one is taken; the invalid one is named.
    f.valid(".devcontainer/rust/devcontainer.json");
    let choice = f.choose().unwrap();
    assert_eq!(choice.why, Why::Project);
    assert_eq!(choice.skipped.len(), 2);
}

#[test]
fn a_fallback_that_is_not_there_is_an_error() {
    let f = Fixture::new();
    let resolver = Resolver::new(Roots {
        project: f.dir.join("project"),
        global: None,
        builtin: None,
    });
    assert_eq!(
        choose(&resolver.list(), FALLBACK).unwrap_err().code,
        "missing_reference"
    );
}

#[test]
fn detect_stack_matches_unambiguous_root_manifests() {
    let f = Fixture::new();
    assert_eq!(detect_stack(&f.dir.join("project")), StackDetection::None);

    f.write("Cargo.toml", "[package]\nname = \"demo\"\n");
    assert_eq!(
        detect_stack(&f.dir.join("project")),
        StackDetection::Detected {
            stack: Stack::Rust,
            manifest: "Cargo.toml",
        }
    );

    let bun = Fixture::new();
    bun.write("package.json", r#"{"name":"app"}"#);
    assert_eq!(
        detect_stack(&bun.dir.join("project")),
        StackDetection::Detected {
            stack: Stack::Node,
            manifest: "package.json",
        }
    );
    // Adding bun.lock promotes package.json to Bun without ambiguity.
    bun.write("bun.lock", "{}");
    assert_eq!(
        detect_stack(&bun.dir.join("project")),
        StackDetection::Detected {
            stack: Stack::Bun,
            manifest: "bun.lock",
        }
    );

    let py = Fixture::new();
    py.write("pyproject.toml", "[project]\nname = \"demo\"\n");
    assert_eq!(
        detect_stack(&py.dir.join("project")),
        StackDetection::Detected {
            stack: Stack::Python,
            manifest: "pyproject.toml",
        }
    );

    // Mixed stacks are reported as ambiguous rather than guessed.
    let mixed = Fixture::new();
    mixed.write("Cargo.toml", "[package]\nname = \"demo\"\n");
    mixed.write("package.json", r#"{"name":"web"}"#);
    assert_eq!(
        detect_stack(&mixed.dir.join("project")),
        StackDetection::Ambiguous {
            matches: vec![(Stack::Rust, "Cargo.toml"), (Stack::Node, "package.json")],
        }
    );
}

#[test]
fn choose_for_project_uses_stack_fallback_only_without_project_definition() {
    let f = Fixture::new();
    let global = f.dir.join("global");
    for id in ["rust", "node", "bun", "python"] {
        let dir = global.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("devcontainer.json"),
            format!(r#"{{"image":"{IMAGE}"}}"#),
        )
        .unwrap();
    }
    let fallbacks = [
        (Stack::Rust, "global:rust"),
        (Stack::Node, "global:node"),
        (Stack::Bun, "global:bun"),
        (Stack::Python, "global:python"),
    ];
    let resolver = Resolver::new(Roots {
        project: f.dir.join("project"),
        global: Some(global),
        builtin: Some(f.dir.join("builtin")),
    });

    f.write("pyproject.toml", "[project]\nname = \"demo\"\n");
    let (choice, detection) = choose_for_project(
        &resolver.list(),
        &f.dir.join("project"),
        &fallbacks,
        FALLBACK,
    )
    .unwrap();
    assert_eq!(choice.reference, "global:python");
    assert_eq!(choice.why, Why::NoDefinition);
    assert_eq!(
        detection,
        StackDetection::Detected {
            stack: Stack::Python,
            manifest: "pyproject.toml",
        }
    );

    // Ambiguous manifests fall back to default_fallback.
    f.write("Cargo.toml", "[package]\nname = \"demo\"\n");
    let (choice, detection) = choose_for_project(
        &resolver.list(),
        &f.dir.join("project"),
        &fallbacks,
        FALLBACK,
    )
    .unwrap();
    assert_eq!(choice.reference, FALLBACK);
    assert!(matches!(detection, StackDetection::Ambiguous { .. }));

    // A valid project definition always overrides manifest detection.
    f.valid(".devcontainer/devcontainer.json");
    let (choice, _) = choose_for_project(
        &resolver.list(),
        &f.dir.join("project"),
        &fallbacks,
        FALLBACK,
    )
    .unwrap();
    assert_eq!(choice.reference, "project:.devcontainer/devcontainer.json");
    assert_eq!(choice.why, Why::Project);
}

#[test]
fn choose_auto_picks_highest_semver_kombuse_stack_or_exact_global_and_falls_back() {
    let f = Fixture::new();
    let global = f.dir.join("global");
    for id in [
        "kombuse-rust-1-2-0",
        "kombuse-rust-1-10-0",
        "kombuse-node-2-0-0",
        "node",
    ] {
        let dir = global.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("devcontainer.json"),
            format!(r#"{{"image":"{IMAGE}"}}"#),
        )
        .unwrap();
    }
    let resolver = Resolver::new(Roots {
        project: f.dir.join("project"),
        global: Some(global),
        builtin: Some(f.dir.join("builtin")),
    });
    let catalog = resolver.list();

    // Highest semver (1.10.0 > 1.2.0) wins for kombuse-<stack>-*.
    assert_eq!(
        stack_fallback(&catalog, Stack::Rust).as_deref(),
        Some("global:kombuse-rust-1-10-0")
    );
    // Exact global:<stack> takes precedence over global:kombuse-<stack>-*.
    assert_eq!(
        stack_fallback(&catalog, Stack::Node).as_deref(),
        Some("global:node")
    );
    // Missing stack returns None.
    assert_eq!(stack_fallback(&catalog, Stack::Python), None);

    // End-to-end choose_auto on a Rust project picks global:kombuse-rust-1-10-0.
    f.write("Cargo.toml", "[package]\nname = \"demo\"\n");
    let (choice, detection) =
        choose_auto(&resolver.list(), &f.dir.join("project"), FALLBACK).unwrap();
    assert_eq!(choice.reference, "global:kombuse-rust-1-10-0");
    assert_eq!(
        detection,
        StackDetection::Detected {
            stack: Stack::Rust,
            manifest: "Cargo.toml",
        }
    );

    // End-to-end choose_auto on a Python project with no Python stack installed falls back.
    let py = Fixture::new();
    py.write("pyproject.toml", "[project]\nname = \"demo\"\n");
    let py_resolver = Resolver::new(Roots {
        project: py.dir.join("project"),
        global: Some(f.dir.join("global")),
        builtin: Some(py.dir.join("builtin")),
    });
    let (choice, detection) =
        choose_auto(&py_resolver.list(), &py.dir.join("project"), FALLBACK).unwrap();
    assert_eq!(choice.reference, FALLBACK);
    assert_eq!(
        detection,
        StackDetection::Detected {
            stack: Stack::Python,
            manifest: "pyproject.toml",
        }
    );
}
