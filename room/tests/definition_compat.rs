//! Frozen records of the definition layer, kept byte for byte since the crate
//! came here from its first home (M0 of that move). A difference here is a
//! behaviour change, not a refactoring; regenerate a golden file only on purpose,
//! with `ROOM_BLESS=1`.
use room::definition::{Resolver, Roots};
mod support;
use serde_json::Value;
use std::fs;
use std::path::Path;
use support::TestDir;

/// Compare with (or, when blessing, write) `tests/golden/definition/<name>.json`.
fn golden(name: &str, actual: &Value) {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/definition/{name}.json"));
    let text = serde_json::to_string_pretty(actual).unwrap() + "\n";
    if std::env::var_os("ROOM_BLESS").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; bless with ROOM_BLESS=1", path.display()));
    assert_eq!(text, expected, "golden {name} changed");
}

/// Replace the test directory in every string, so the record holds no host path.
fn portable(value: Value, root: &Path) -> Value {
    fn walk(value: Value, root: &str) -> Value {
        match value {
            Value::String(s) => Value::String(s.replace(root, "<root>")),
            Value::Array(a) => Value::Array(a.into_iter().map(|v| walk(v, root)).collect()),
            Value::Object(o) => {
                Value::Object(o.into_iter().map(|(k, v)| (k, walk(v, root))).collect())
            }
            other => other,
        }
    }
    walk(value, root.to_str().unwrap())
}

const GLOBAL: &str = "// shared base\n{\n  \"name\": \"Rust\",\n  \"image\": \"registry.example/rust:1@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\n  \"containerEnv\": {\"RUST_BACKTRACE\": \"1\",},\n  \"postCreateCommand\": \"echo global\",\n}\n";
const LAYER: &str =
    "{\"containerEnv\": {\"CARGO_TERM_COLOR\": \"always\"}, \"forwardPorts\": [8080]}\n";
const ENTRY: &str = "{\n  /* project entry */\n  \"name\": \"Project\",\n  \"customizations\": {\"kai\": {\"version\": 1, \"extends\": [\"global:rust\", \"./layers/project.json\"]}, \"vscode\": {\"extensions\": [\"child\"]}},\n  \"containerEnv\": {\"RUST_BACKTRACE\": \"full\"},\n  \"postStartCommand\": [\"cargo\", \"--version\"]\n}\n";

fn fixture() -> (TestDir, Resolver) {
    let dir = TestDir::new("environment-compat");
    let files = [
        ("global/rust/devcontainer.json", GLOBAL),
        ("project/.devcontainer/layers/project.json", LAYER),
        ("project/.devcontainer/devcontainer.json", ENTRY),
        ("project/.devcontainer/broken/devcontainer.json", "{broken"),
    ];
    for (path, text) in files {
        let p = dir.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    let resolver = Resolver::new(Roots {
        project: dir.join("project"),
        global: Some(dir.join("global")),
        builtin: None,
    });
    (dir, resolver)
}

#[test]
fn source_revision_follows_the_documented_algorithm_and_is_frozen() {
    let (_dir, resolver) = fixture();
    let r = resolver
        .inspect("project:.devcontainer/devcontainer.json")
        .unwrap();
    // kai-devcontainer/1: SHA-256 over a frozen domain separator, then each
    // ordered source's identity and text, each preceded by its u64 BE length.
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(b"kai-environment-sources/1\0");
    for source in &r.sources {
        for bytes in [source.identity.as_bytes(), source.text.as_bytes()] {
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
    }
    assert_eq!(r.source_revision, format!("{:x}", hash.finalize()));
    let identities: Vec<_> = r.sources.iter().map(|s| s.identity.as_str()).collect();
    assert_eq!(
        identities,
        [
            "global:rust/devcontainer.json",
            "project:.devcontainer/layers/project.json",
            "project:.devcontainer/devcontainer.json"
        ]
    );
    // Prepared copies store this value; a different one reports "definition changed".
    assert_eq!(
        r.source_revision,
        "5dcf33873de9dcf13c5f4dcf4889b1e0b1460c1c0fb6838dd35e3f0b0f5e7bf0"
    );
}

#[test]
fn resolved_record_is_frozen() {
    let (dir, resolver) = fixture();
    let r = resolver
        .inspect("project:.devcontainer/devcontainer.json")
        .unwrap();
    golden(
        "resolved",
        &portable(serde_json::to_value(&r).unwrap(), dir.path()),
    );
}

#[test]
fn list_record_is_frozen() {
    let (dir, resolver) = fixture();
    golden(
        "list",
        &portable(serde_json::to_value(resolver.list()).unwrap(), dir.path()),
    );
}

#[test]
fn export_record_and_files_are_frozen() {
    let (dir, resolver) = fixture();
    let out = dir.join("export");
    let receipt = resolver
        .export("project:.devcontainer/devcontainer.json", &out)
        .unwrap();
    let mut files = serde_json::Map::new();
    for name in &receipt.files {
        files.insert(
            name.clone(),
            Value::String(fs::read_to_string(out.join(name)).unwrap()),
        );
    }
    let record = serde_json::json!({"receipt": receipt, "files": files});
    golden("export", &portable(record, dir.path()));
}
