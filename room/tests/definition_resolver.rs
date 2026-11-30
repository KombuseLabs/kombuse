//! Synthetic file fixtures; no network, image preparation or hook execution.
use room::definition::{Command, MAX_FILE_BYTES, MAX_TOTAL_BYTES, Resolver, Roots, Status};
mod support;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use support::TestDir;

struct Fixture {
    dir: TestDir,
    resolver: Resolver,
}
impl Fixture {
    fn new() -> Self {
        let dir = TestDir::new("environment");
        for path in ["project", "global", "builtin"] {
            fs::create_dir(dir.join(path)).unwrap();
        }
        let resolver = Resolver::new(Roots {
            project: dir.join("project"),
            global: Some(dir.join("global")),
            builtin: Some(dir.join("builtin")),
        });
        Self { dir, resolver }
    }
    fn raw(&self, path: &str, text: &str) {
        let p = self.dir.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    fn write(&self, path: &str, value: Value) {
        self.raw(path, &serde_json::to_string_pretty(&value).unwrap());
    }
    fn entry(&self, value: Value) {
        self.write("project/.devcontainer/devcontainer.json", value);
    }
    fn resolve(&self) -> room::definition::Resolved {
        self.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap()
    }
}
fn image() -> String {
    format!("registry.example/rust:1@sha256:{}", "a".repeat(64))
}
fn extending(parents: &[&str]) -> Value {
    json!({"customizations":{"kai":{"version":1,"extends":parents}}})
}

#[test]
fn global_plus_project_fragment_merges_and_preserves_snapshots() {
    let f = Fixture::new();
    f.write("global/rust/devcontainer.json",json!({"image":image(),"name":"Rust","containerEnv":{"RUST_BACKTRACE":"1"},"postCreateCommand":"echo global","customizations":{"vscode":{"extensions":["base"]}}}));
    f.write(
        "project/.devcontainer/layers/project.json",
        json!({"containerEnv":{"CARGO_TERM_COLOR":"always"},"forwardPorts":[3000,8080]}),
    );
    let mut project = extending(&["global:rust", "./layers/project.json"]);
    project["name"] = json!("Project");
    project["containerEnv"] = json!({"RUST_BACKTRACE":"full"});
    project["forwardPorts"] = json!([3000]);
    project["postCreateCommand"] = json!(["cargo", "--version"]);
    project["customizations"]["vscode"] = json!({"extensions":["child"]});
    f.entry(project);
    let r = f.resolve();
    assert_eq!(r.plan.container_env.get("RUST_BACKTRACE").unwrap(), "full");
    assert_eq!(
        r.plan.container_env.get("CARGO_TERM_COLOR").unwrap(),
        "always"
    );
    assert_eq!(r.plan.forward_ports, [3000, 8080]);
    assert_eq!(
        r.plan.post_create_commands,
        [
            Command::Shell("echo global".into()),
            Command::Argv(vec!["cargo".into(), "--version".into()])
        ]
    );
    assert_eq!(
        r.plan.unapplied_customizations["vscode"],
        json!({"extensions":["child"]})
    );
    assert_eq!(r.plan.workspace_folder, "/workspace");
    assert_eq!(r.plan.remote_user, "1000");
    assert_eq!(
        r.sources
            .iter()
            .map(|s| s.identity.as_str())
            .collect::<Vec<_>>(),
        [
            "global:rust/devcontainer.json",
            "project:.devcontainer/layers/project.json",
            "project:.devcontainer/devcontainer.json"
        ]
    );
    assert_eq!(r.source_revision, f.resolve().source_revision);
    let saved = r.sources[0].text.clone();
    f.raw(
        "global/rust/devcontainer.json",
        &(saved.clone() + "\n// comment only\n"),
    );
    let changed = f.resolve();
    assert_ne!(r.source_revision, changed.source_revision);
    assert_eq!(r.plan, changed.plan);
    assert_eq!(r.sources[0].text, saved);
}

#[test]
fn jsonc_comments_commas_and_string_delimiters_are_not_confused() {
    let f = Fixture::new();
    f.raw(
        "project/.devcontainer/devcontainer.json",
        &format!(
            r#"{{
// line comment
"image": "{}", /* comment é with ] }} */
"containerEnv": {{ "URL": "https://example.test/a//b/*c*/", }},
"postCreateCommand": ["echo", "quote: \" and slash: \\",],
}}"#,
            image()
        ),
    );
    assert_eq!(
        f.resolve().plan.container_env["URL"],
        "https://example.test/a//b/*c*/"
    );
}

#[test]
fn syntax_errors_keep_line_column_and_reject_duplicate_keys_everywhere() {
    let f = Fixture::new();
    for text in [
        "{,}",
        "[,]",
        r#"{"name":"a","name":"b"}"#,
        r#"{"customizations":{"other":{"x":1,"x":2}}}"#,
        "{\n  /* unterminated",
        "{\n \"name\":\n}",
        "{\"name\":'single quotes'}",
        "{} {}",
        "{\"name\": [1,,]}",
    ] {
        f.raw("project/.devcontainer/devcontainer.json", text);
        let e = f
            .resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err();
        assert_eq!(e.code, "syntax", "{text}: {e}");
        assert!(e.line.unwrap() > 0);
        assert!(e.column.unwrap() > 0);
    }
    f.raw(
        "project/.devcontainer/devcontainer.json",
        "{\n// comment\n\"name\":\n}",
    );
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .line,
        Some(4)
    );
}

#[test]
fn fields_are_validated_before_merge_and_no_host_values_expand() {
    let f = Fixture::new();
    let cases = [
        (json!({"build":"Dockerfile"}), "unsupported_field"),
        (json!({"unknown":true}), "unsupported_field"),
        (json!({"remoteUser":"root"}), "unsupported_value"),
        (json!({"workspaceFolder":"/elsewhere"}), "unsupported_value"),
        (json!({"containerEnv":{"A":null}}), "invalid_type"),
        (
            json!({"containerEnv":{"A":"${localEnv:SECRET}"}}),
            "unsupported_value",
        ),
        (json!({"containerEnv":{"HOME":"/tmp"}}), "reserved_env"),
        (json!({"containerEnv":{"KAI_CONTROL":"x"}}), "reserved_env"),
        (json!({"containerEnv":{"A=B":"x"}}), "invalid_env_name"),
        (json!({"forwardPorts":[0]}), "invalid_ports"),
        (json!({"forwardPorts":[65536]}), "invalid_ports"),
        (json!({"forwardPorts":["3000"]}), "invalid_ports"),
        (
            json!({"postCreateCommand":{"parallel":"echo"}}),
            "unsupported_value",
        ),
        (json!({"postStartCommand":[]}), "unsupported_value"),
        (
            json!({"customizations":{"kai":{"version":2}}}),
            "unsupported_value",
        ),
        (
            json!({"customizations":{"kai":{"version":1,"typo":[]}}}),
            "unsupported_field",
        ),
        (
            json!({"customizations":{"kai":{"version":1,"extends":[3]}}}),
            "invalid_type",
        ),
        (json!({"image":"rust:latest"}), "invalid_image"),
        (
            json!({"image":format!("../rust@sha256:{}","a".repeat(64))}),
            "invalid_image",
        ),
        (
            json!({"image":format!("https://host/rust@sha256:{}","a".repeat(64))}),
            "invalid_image",
        ),
    ];
    for (bad, code) in cases {
        f.write("project/.devcontainer/base.json", bad);
        let mut child = extending(&["./base.json"]);
        child["image"] = json!(image());
        child["remoteUser"] = json!("1000");
        f.entry(child);
        let e = f
            .resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err();
        assert_eq!(e.code, code, "{e}");
        assert_eq!(e.chain.len(), 2);
    }
    f.entry(json!({"image":image(),"postCreateCommand":"echo ${HOME}","customizations":{"editor":{"value":"${localEnv:UNAPPLIED}"}}}));
    assert!(matches!(
        f.resolve().plan.post_create_commands[0],
        Command::Shell(_)
    ));
}

#[test]
fn diamond_applies_shared_parent_once_in_first_encounter_order() {
    let f = Fixture::new();
    f.write(
        "project/.devcontainer/base.json",
        json!({"image":image(),"postCreateCommand":"base","containerEnv":{"ORDER":"base"}}),
    );
    for id in ["left", "right"] {
        let mut v = extending(&["./base.json"]);
        v["postCreateCommand"] = json!(id);
        v["containerEnv"] = json!({"ORDER":id});
        f.write(&format!("project/.devcontainer/{id}.json"), v);
    }
    let mut entry = extending(&["./left.json", "./right.json"]);
    entry["postCreateCommand"] = json!("child");
    f.entry(entry);
    let r = f.resolve();
    assert_eq!(r.sources.len(), 4);
    assert_eq!(r.plan.container_env["ORDER"], "right");
    assert_eq!(
        r.plan.post_create_commands,
        ["base", "left", "right", "child"].map(|s| Command::Shell(s.into()))
    );
}

#[test]
fn cycles_missing_and_outside_references_include_chain() {
    let f = Fixture::new();
    f.entry(extending(&["./a.json"]));
    f.write(
        "project/.devcontainer/a.json",
        extending(&["./devcontainer.json"]),
    );
    let e = f
        .resolver
        .inspect("project:.devcontainer/devcontainer.json")
        .unwrap_err();
    assert_eq!(e.code, "cycle");
    assert_eq!(e.chain.len(), 3);
    for (reference, code) in [
        ("./missing.json", "missing_reference"),
        ("../../outside.json", "outside_root"),
        ("https://example.test/file.json", "invalid_reference"),
        ("/tmp/file.json", "invalid_reference"),
        ("~/.config/base.json", "invalid_reference"),
        ("project:.devcontainer.json", "invalid_reference"),
    ] {
        f.write("outside.json", json!({"image":image()}));
        f.entry(extending(&[reference]));
        let e = f
            .resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err();
        assert_eq!(e.code, code, "{e}");
        assert_eq!(e.chain.last().unwrap(), reference);
    }
    f.write(
        "global/rust/devcontainer.json",
        extending(&["../other/devcontainer.json"]),
    );
    f.write("global/other/devcontainer.json", json!({"image":image()}));
    assert_eq!(
        f.resolver.inspect("global:rust").unwrap_err().code,
        "outside_root"
    );
}

#[cfg(unix)]
#[test]
fn symlinks_cannot_escape_and_aliases_do_not_repeat_hooks() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    f.write("outside.json", json!({"image":image()}));
    f.entry(extending(&["./link.json"]));
    symlink(
        f.dir.join("outside.json"),
        f.dir.join("project/.devcontainer/link.json"),
    )
    .unwrap();
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "outside_root"
    );
    fs::remove_file(f.dir.join("project/.devcontainer/link.json")).unwrap();
    f.write(
        "project/.devcontainer/base.json",
        json!({"image":image(),"postStartCommand":"base"}),
    );
    symlink("base.json", f.dir.join("project/.devcontainer/link.json")).unwrap();
    f.entry(extending(&["./base.json", "./link.json"]));
    assert_eq!(f.resolve().plan.post_start_commands.len(), 1);
    symlink(
        f.dir.join("project/.devcontainer"),
        f.dir.join("global/escape"),
    )
    .unwrap();
    assert_eq!(
        f.resolver.inspect("global:escape").unwrap_err().code,
        "outside_root"
    );
}

#[test]
fn discovery_is_scoped_shallow_sorted_and_retains_invalid_entries() {
    let f = Fixture::new();
    f.entry(json!({"image":image(),"name":"same"}));
    f.write("project/.devcontainer.json", json!({"image":image()}));
    f.write(
        "project/.devcontainer/other/devcontainer.json",
        json!({"image":image()}),
    );
    f.write(
        "project/.devcontainer/deeper/nested/devcontainer.json",
        json!({"image":image()}),
    );
    f.write(
        "global/same/devcontainer.json",
        json!({"image":image(),"name":"same"}),
    );
    f.raw("global/broken/devcontainer.json", "{ broken }");
    f.write("builtin/basic/devcontainer.json", json!({"image":image()}));
    f.write(".devcontainer/devcontainer.json", json!({"image":image()}));
    let c = f.resolver.list();
    assert!(c.diagnostics.is_empty(), "{:?}", c.diagnostics);
    assert_eq!(c.entries.len(), 6);
    assert_eq!(
        c.entries
            .iter()
            .map(|e| e.reference.as_str())
            .collect::<Vec<_>>(),
        [
            "project:.devcontainer.json",
            "project:.devcontainer/devcontainer.json",
            "project:.devcontainer/other/devcontainer.json",
            "global:broken",
            "global:same",
            "builtin:basic"
        ]
    );
    assert_eq!(c.entries[3].status, Status::Invalid);
    assert!(c.entries[3].error.is_some());
    assert_ne!(c.entries[1].reference, c.entries[4].reference);
    assert_eq!(c.entries[1].name, c.entries[4].name);
}

#[test]
fn builtin_aliases_work_but_global_cannot_reference_project() {
    let f = Fixture::new();
    f.write("builtin/base/devcontainer.json", json!({"image":image()}));
    f.write(
        "global/rust/devcontainer.json",
        extending(&["builtin:base"]),
    );
    f.entry(extending(&["global:rust"]));
    assert_eq!(f.resolve().sources.len(), 3);
    f.write(
        "global/rust/devcontainer.json",
        extending(&["project:.devcontainer.json"]),
    );
    assert_eq!(
        f.resolver.inspect("global:rust").unwrap_err().code,
        "invalid_reference"
    );
}

#[test]
fn limits_bound_depth_count_file_and_total_bytes() {
    let f = Fixture::new();
    for i in (0..=17).rev() {
        let v = if i == 17 {
            json!({"image":image()})
        } else {
            extending(&[&format!("./{next}.json", next = i + 1)])
        };
        f.write(&format!("project/.devcontainer/{i}.json"), v);
    }
    f.entry(extending(&["./2.json"]));
    assert_eq!(f.resolve().sources.len(), 17);
    f.entry(extending(&["./1.json"]));
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "limit"
    );
    let parents = (0..32)
        .map(|i| format!("./many-{i}.json"))
        .collect::<Vec<_>>();
    for (i, p) in parents.iter().enumerate() {
        f.write(
            &format!("project/.devcontainer/{}", &p[2..]),
            if i == 0 {
                json!({"image":image()})
            } else {
                json!({})
            },
        );
    }
    f.entry(extending(
        &parents[..31].iter().map(String::as_str).collect::<Vec<_>>(),
    ));
    assert_eq!(f.resolve().sources.len(), 32);
    f.entry(extending(
        &parents.iter().map(String::as_str).collect::<Vec<_>>(),
    ));
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "limit"
    );
    let base = serde_json::to_string(&json!({"image":image()})).unwrap();
    f.raw(
        "project/.devcontainer/devcontainer.json",
        &format!("{base}{}", " ".repeat(MAX_FILE_BYTES - base.len())),
    );
    assert!(f.resolve().sources.len() == 1);
    f.raw(
        "project/.devcontainer/devcontainer.json",
        &format!("{base}{}", " ".repeat(MAX_FILE_BYTES - base.len() + 1)),
    );
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "limit"
    );
    for p in &parents[..17] {
        f.raw(
            &format!("project/.devcontainer/{}", &p[2..]),
            &format!("{{}}{}", " ".repeat(MAX_TOTAL_BYTES / 16 - 2)),
        );
    }
    f.entry(extending(
        &parents[..17].iter().map(String::as_str).collect::<Vec<_>>(),
    ));
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "limit"
    );
}

#[test]
fn composed_port_limit_is_checked_and_empty_values_do_not_delete() {
    let f = Fixture::new();
    f.write("project/.devcontainer/base.json",json!({"image":image(),"containerEnv":{"KEEP":"yes"},"forwardPorts":(1..=16).collect::<Vec<_>>()}));
    let mut v = extending(&["./base.json"]);
    v["containerEnv"] = json!({});
    v["forwardPorts"] = json!([]);
    f.entry(v.clone());
    assert_eq!(f.resolve().plan.forward_ports.len(), 16);
    assert_eq!(f.resolve().plan.container_env["KEEP"], "yes");
    v["forwardPorts"] = json!([17]);
    f.entry(v);
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "limit"
    );
}

#[test]
fn missing_optional_roots_are_empty_but_bad_roots_and_utf8_are_reported() {
    let f = Fixture::new();
    let r = Resolver::new(Roots {
        project: f.dir.join("project"),
        global: Some(f.dir.join("absent")),
        builtin: None,
    });
    assert!(r.list().diagnostics.is_empty());
    f.raw("global-file", "{}");
    let r = Resolver::new(Roots {
        project: f.dir.join("project"),
        global: Some(f.dir.join("global-file")),
        builtin: None,
    });
    assert_eq!(r.list().diagnostics.len(), 1);
    f.entry(json!({}));
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "missing_image"
    );
    fs::write(
        f.dir.join("project/.devcontainer/devcontainer.json"),
        [0xff],
    )
    .unwrap();
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "invalid_utf8"
    );
}

#[test]
fn xdg_and_home_resolution_is_explicit() {
    let f = Fixture::new();
    assert_eq!(
        Roots::global_directory(Some(f.dir.path()), Some(Path::new("/unused"))),
        Some(f.dir.join("kai/environments"))
    );
    assert_eq!(
        Roots::global_directory(Some(Path::new("relative")), Some(f.dir.path())),
        Some(f.dir.join(".config/kai/environments"))
    );
    assert_eq!(Roots::global_directory(None, None), None);
}

#[test]
fn a_later_deep_path_through_an_already_visited_node_still_hits_depth_limit() {
    let f = Fixture::new();
    for i in (0..10).rev() {
        let v = if i == 9 {
            json!({"image":image()})
        } else {
            extending(&[&format!("./shared-{}.json", i + 1)])
        };
        f.write(&format!("project/.devcontainer/shared-{i}.json"), v);
        let v = if i == 9 {
            extending(&["./shared-0.json"])
        } else {
            extending(&[&format!("./deep-{}.json", i + 1)])
        };
        f.write(&format!("project/.devcontainer/deep-{i}.json"), v);
    }
    f.entry(extending(&["./shared-0.json", "./deep-0.json"]));
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "limit"
    );
}

#[test]
fn root_and_entry_shapes_do_not_silently_turn_into_an_empty_catalog() {
    let f = Fixture::new();
    f.raw("project/.devcontainer", "{}");
    assert!(!f.resolver.list().diagnostics.is_empty());
    fs::remove_file(f.dir.join("project/.devcontainer")).unwrap();
    fs::create_dir_all(f.dir.join("project/.devcontainer/devcontainer.json")).unwrap();
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "invalid_file"
    );
    for reference in [
        "project:../devcontainer.json",
        "global:Bad",
        "global:two--hyphens",
        "global:-bad",
        "global:bad-",
        "global:",
        "project:.devcontainer/Bad/devcontainer.json",
        "rust",
        "project:.devcontainer//one/devcontainer.json",
    ] {
        assert_eq!(
            f.resolver.inspect(reference).unwrap_err().code,
            "invalid_reference",
            "{reference}"
        );
    }
}

#[test]
fn ordinary_json_values_and_fixed_profile_defaults_are_preserved() {
    let f = Fixture::new();
    f.entry(json!({"image":image(),"workspaceFolder":"/workspace","remoteUser":"1000","userEnvProbe":"none","updateRemoteUserUID":false,"shutdownAction":"none","overrideCommand":true,"waitFor":"postCreateCommand","customizations":{"other":{"null":null,"bool":true,"integer":-3,"float":1.25,"array":[false,null,"text"]}}}));
    let r = f.resolve();
    assert!(!r.plan.update_remote_user_uid);
    assert!(r.plan.override_command);
    assert_eq!(
        r.plan.unapplied_customizations["other"]["array"],
        json!([false, null, "text"])
    );
    assert_eq!(r.plan.unapplied_customizations["other"]["float"], 1.25);
    for name in [
        "rust",
        "library/rust",
        "localhost:5000/team/rust",
        "registry.example:443/team/rust:V1_0",
        "team/some__name",
        "team/some---name",
    ] {
        f.entry(json!({"image":format!("{name}@sha256:{}","0".repeat(64))}));
        f.resolve();
    }
    for name in [
        "/rust",
        "./rust",
        "rust/",
        "rust//base",
        "team/Bad",
        "host:bad/rust",
        "host:99999/rust",
        "rust;echo",
        "team/a..b",
        "team/a___b",
    ] {
        f.entry(json!({"image":format!("{name}@sha256:{}","0".repeat(64))}));
        assert_eq!(
            f.resolver
                .inspect("project:.devcontainer/devcontainer.json")
                .unwrap_err()
                .code,
            "invalid_image",
            "{name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn nonregular_sources_and_dangling_links_are_visible_without_reads() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    f.entry(extending(&["./broken.json"]));
    symlink(
        "missing.json",
        f.dir.join("project/.devcontainer/broken.json"),
    )
    .unwrap();
    assert_eq!(
        f.resolver
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap_err()
            .code,
        "missing_reference"
    );
    symlink("missing", f.dir.join("global/dangling")).unwrap();
    let list = f.resolver.list();
    assert!(
        list.entries
            .iter()
            .any(|e| e.reference == "global:dangling" && e.status == Status::Invalid)
    );
}

#[test]
fn duplicate_references_count_as_one_source() {
    let f = Fixture::new();
    f.write(
        "project/.devcontainer/base.json",
        json!({"image":image(),"postStartCommand":["echo","once"]}),
    );
    f.entry(extending(&["./base.json"; 40]));
    let r = f.resolve();
    assert_eq!(r.sources.len(), 2);
    assert_eq!(r.plan.post_start_commands.len(), 1);
}

#[test]
fn export_rewrites_global_aliases_preserves_comments_and_resolves_in_isolated_project() {
    let f = Fixture::new();
    f.raw(
        "global/rust/layers/defaults.jsonc",
        &format!(
            "// shared global layer\n{{\n  \"image\": \"{}\",\n  \"containerEnv\": {{ \"BASE\": \"1\" }},\n  \"postCreateCommand\": \"echo base\",\n}}\n",
            image()
        ),
    );
    f.raw(
        "global/rust/devcontainer.json",
        "// global entry\n{\n  \"name\": \"Global Rust\",\n  \"customizations\": {\n    \"kai\": {\n      \"version\": 1,\n      \"extends\": [\"./layers/defaults.jsonc\"],\n    },\n  },\n  \"forwardPorts\": [3000],\n}\n",
    );
    f.raw(
        "project/.devcontainer/layers/local.jsonc",
        "{\n  \"containerEnv\": { \"LOCAL\": \"yes\" },\n  \"forwardPorts\": [8080]\n}\n",
    );
    f.raw(
        "project/.devcontainer/devcontainer.json",
        "// project entry comment\n{\n  \"name\": \"My Rust\",\n  \"customizations\": {\n    \"kai\": {\n      \"version\": 1,\n      \"extends\": [\"global:rust\", \"./layers/local.jsonc\"]\n    }\n  },\n  \"containerEnv\": { \"BASE\": \"override\" },\n  \"postStartCommand\": [\"cargo\", \"--version\"]\n}\n",
    );

    let original = f.resolve();
    let exported_dir = f.dir.join("exported");
    let receipt = f
        .resolver
        .export("project:.devcontainer/devcontainer.json", &exported_dir)
        .unwrap();
    assert_eq!(receipt.format, "room-environment-export/1");
    assert_eq!(receipt.source_revision, original.source_revision);
    assert_eq!(receipt.files.last().unwrap(), "devcontainer.json");

    // Comments are preserved in exported files.
    let exported_entry = fs::read_to_string(exported_dir.join("devcontainer.json")).unwrap();
    assert!(exported_entry.contains("// project entry comment"));
    assert!(!exported_entry.contains("global:rust"));

    // Refuses to overwrite non-empty destination.
    assert!(
        f.resolver
            .export("project:.devcontainer/devcontainer.json", &exported_dir)
            .is_err()
    );

    // Copy into a second project with NO global directory and verify identical effective plan.
    let project2 = f.dir.join("project2");
    fs::create_dir_all(project2.join(".devcontainer/layers")).unwrap();
    for rel in &receipt.files {
        fs::copy(
            exported_dir.join(rel),
            project2.join(".devcontainer").join(rel),
        )
        .unwrap();
    }
    let isolated = Resolver::new(Roots {
        project: project2,
        global: None,
        builtin: None,
    });
    let resolved2 = isolated
        .inspect("project:.devcontainer/devcontainer.json")
        .unwrap();
    assert_eq!(resolved2.plan, original.plan);
}

#[test]
fn room_namespace_composes_and_both_namespaces_together_are_refused() {
    let f = Fixture::new();
    f.write(
        "global/rust/devcontainer.json",
        json!({"image":image(),"name":"Rust"}),
    );
    f.entry(
        json!({"name":"New","customizations":{"room":{"version":1,"extends":["global:rust"]}}}),
    );
    let r = f.resolve();
    assert_eq!(r.plan.image, image());
    assert_eq!(r.support_profile, "room-devcontainer/1");
    assert!(r.plan.unapplied_customizations.is_empty());
    f.entry(json!({"customizations":{"room":{"version":1,"extends":["global:rust"]},"kai":{"version":1}}}));
    let e = f
        .resolver
        .inspect("project:.devcontainer/devcontainer.json")
        .unwrap_err();
    assert_eq!(e.code, "unsupported_field");
}
