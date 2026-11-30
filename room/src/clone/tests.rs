use super::*;
use microvm::backend::BackendId;
use std::process::Command;

#[test]
fn only_github_https_urls_name_a_repository() {
    for url in [
        "https://github.com/owner/name",
        "https://github.com/owner/name/",
        "https://github.com/owner/name.git",
        "https://github.com/owner/name.git/",
    ] {
        let repo = Repository::parse(url).unwrap();
        assert_eq!(repo.url(), "https://github.com/owner/name.git", "{url}");
    }
    assert_eq!(
        Repository::parse("https://github.com/my-org/a.b_c-d")
            .unwrap()
            .url(),
        "https://github.com/my-org/a.b_c-d.git"
    );
    for url in [
        "http://github.com/owner/name",
        "git@github.com:owner/name.git",
        "ssh://git@github.com/owner/name",
        "file:///tmp/repo",
        "https://gitlab.com/owner/name",
        "https://github.com.evil/owner/name",
        "https://github.com/owner",
        "https://github.com/owner/name/tree/main",
        "https://github.com/-owner/name",
        "https://github.com/owner/..",
        "https://github.com/owner/na me",
        "https://github.com/owner/name?x=1",
        "https://user:token@github.com/owner/name",
    ] {
        assert!(Repository::parse(url).is_err(), "{url}");
    }
}

#[test]
fn references_are_narrow_and_never_options() {
    for reference in [
        "main",
        "v1.2.3",
        "release/1.x",
        "feature_a-b",
        &"a".repeat(40),
    ] {
        check_reference(reference).unwrap();
    }
    for reference in [
        "",
        "-x",
        "--upload-pack=touch",
        "/main",
        "main/",
        ".hidden",
        "a/.b",
        "a..b",
        "a//b",
        "x.lock",
        "a b",
        "a:b",
        "a~1",
        "a^",
        &"a".repeat(256),
    ] {
        assert!(check_reference(reference).is_err(), "{reference:?}");
    }
}

#[test]
fn the_recipe_keeps_microvms_image_rules() {
    microvm::image::check_recipe(RECIPE).unwrap();
    assert_eq!(recipe(room::platform::X86_64), RECIPE);
    let arm = recipe(room::platform::AARCH64);
    microvm::image::check_recipe(&arm).unwrap();
    assert!(arm.contains("FROM --platform=linux/arm64 debian:bookworm-slim@sha256:"));
    assert!(!arm.contains("amd64"));
}

#[test]
fn the_run_reaches_github_only_and_returns_its_tree() {
    let request = Request::new("https://github.com/owner/name", Some("v1")).unwrap();
    let spec = spec(&request, spec_image());
    spec.validate().unwrap();
    assert_eq!(
        spec.ways_out.egress.as_ref().unwrap().allow,
        vec!["github.com:443"]
    );
    assert!(spec.ways_out.ports.is_empty() && spec.ways_in.is_empty());
    assert!(spec.tree.as_ref().unwrap().output);
    // git refuses a tree another user owns; the tree is the command user's.
    assert_eq!(spec.command.user.map(|u| u.uid), Some(1000));
    assert_eq!(
        &spec.command.argv[3..],
        [
            "room-clone",
            "https://github.com/owner/name.git",
            "v1",
            "/job/tree"
        ]
    );
    let default = Request::new("https://github.com/owner/name", None).unwrap();
    let spec = super::spec(&default, spec_image());
    assert_eq!(spec.command.argv[5], "HEAD");
}

fn spec_image() -> microvm::Artifact {
    microvm::Artifact {
        path: "/images/git.sqfs".into(),
        version: None,
        sha256: "a".repeat(64),
    }
}

/// `git` with no configuration but what the test gives.
fn git(dir: &Path, home: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_NAME", "A")
        .env("GIT_COMMITTER_EMAIL", "a@example.invalid")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    c
}

fn ok(c: &mut Command) -> String {
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// A repository with two commits on `main`, a tag on the first and a
/// branch `next` on the second, which also has a hook in its `.git`.
fn upstream(t: &Path) -> (PathBuf, String, String) {
    let repo = t.join("upstream");
    fs::create_dir(&repo).unwrap();
    ok(git(&repo, t).args(["-c", "init.defaultBranch=main", "init", "-q"]));
    ok(git(&repo, t).args(["config", "uploadpack.allowAnySHA1InWant", "true"]));
    fs::write(repo.join("README.md"), "one\n").unwrap();
    ok(git(&repo, t).args(["add", "."]));
    ok(git(&repo, t).args(["commit", "-q", "-m", "one"]));
    ok(git(&repo, t).args(["tag", "v1"]));
    let first = ok(git(&repo, t).args(["rev-parse", "HEAD"]))
        .trim()
        .to_string();
    fs::write(repo.join("README.md"), "two\n").unwrap();
    ok(git(&repo, t).args(["commit", "-q", "-am", "two"]));
    ok(git(&repo, t).args(["branch", "next"]));
    let second = ok(git(&repo, t).args(["rev-parse", "HEAD"]))
        .trim()
        .to_string();
    (repo, first, second)
}

/// The script as the guest runs it, on the host, against a local
/// repository: `file://` is let through only where the test says so.
fn script(t: &Path, url: &str, reference: &str, tree: &Path, file: bool) -> std::process::Output {
    let mut c = Command::new("sh");
    c.current_dir(t)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", t)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", SCRIPT, "room-clone", url, reference])
        .arg(tree);
    if file {
        c.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
            .env("GIT_CONFIG_VALUE_0", "always");
    }
    c.output().unwrap()
}

#[test]
fn the_script_checks_out_the_asked_reference_with_its_git_and_no_hooks() {
    let t = tempfile::tempdir().unwrap();
    let t = t.path();
    let (repo, first, second) = upstream(t);
    let url = format!("file://{}", repo.display());
    for (n, (reference, commit, readme)) in [
        ("HEAD", &second, "two\n"),
        ("v1", &first, "one\n"),
        ("next", &second, "two\n"),
        (first.as_str(), &first, "one\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let tree = t.join(format!("tree-{n}"));
        let out = script(t, &url, reference, &tree, true);
        assert!(
            out.status.success(),
            "{reference}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        let head = stdout.lines().last().unwrap();
        let tree_object = ok(git(&tree, t).args(["rev-parse", "HEAD^{tree}"]));
        assert_eq!(
            head,
            format!("room-head {commit} {}", tree_object.trim()),
            "{reference}"
        );
        assert_eq!(fs::read_to_string(tree.join("README.md")).unwrap(), readme);
        assert!(!tree.join(".git/hooks").exists(), "{reference}");
        assert_eq!(
            ok(git(&tree, t).args(["remote", "get-url", "origin"])).trim(),
            url
        );
        // Depth 1: the commit has no parent here.
        assert_eq!(
            ok(git(&tree, t).args(["rev-list", "--count", "HEAD"])).trim(),
            "1"
        );
    }
}

#[test]
fn the_script_refuses_every_protocol_but_https() {
    let t = tempfile::tempdir().unwrap();
    let t = t.path();
    let (repo, _, _) = upstream(t);
    let out = script(
        t,
        &format!("file://{}", repo.display()),
        "HEAD",
        &t.join("tree"),
        false,
    );
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("transport 'file' not allowed"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A clone run's directory as a backend leaves it: the tree, its streams.
fn run_dir(partial: &Path, stdout: &str, stderr: &str) -> RunResult {
    let out = partial.join("run/out");
    fs::create_dir_all(out.join("tree/.git/objects")).unwrap();
    fs::write(out.join("tree/.git/HEAD"), "1111\n").unwrap();
    fs::write(out.join("tree/README.md"), "one\n").unwrap();
    fs::write(out.join("stdout"), stdout).unwrap();
    fs::write(out.join("stderr"), stderr).unwrap();
    let mut result = RunResult::new(BackendId::Firecracker, Outcome::Exited);
    result.exit_code = Some(0);
    result.tree_sha256 = Some(microvm::tree::identify(&out.join("tree")).unwrap().sha256);
    result
}

#[test]
fn a_finished_clone_is_recorded_and_read_back_while_its_tree_is_unchanged() {
    let t = room::test_dir();
    let partial = t.path().join(".clone.partial");
    let (commit, tree) = ("1".repeat(40), "2".repeat(40));
    let result = run_dir(&partial, &format!("room-head {commit} {tree}\n"), "");
    let request = Request::new("https://github.com/owner/name", Some("main")).unwrap();
    let record = finish(&request, &result, &partial).unwrap();
    assert_eq!(
        record.origin,
        Origin {
            url: "https://github.com/owner/name.git".into(),
            reference: Some("main".into()),
            commit,
            tree,
        }
    );
    assert!(!record.submodules);
    let destination = t.path().join("clone");
    fs::rename(&partial, &destination).unwrap();
    let clone = Clone::read(&destination).unwrap();
    assert_eq!(clone.record, record);
    assert!(clone.tree().join(".git/HEAD").exists());
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(destination.join(RECORD)).unwrap()).unwrap();
    assert_eq!(json["format"], FORMAT);
    fs::write(clone.tree().join("README.md"), "changed\n").unwrap();
    assert!(
        Clone::read(&destination)
            .unwrap_err()
            .to_string()
            .contains("changed")
    );
}

/// What a case changes in a successful result.
type Change = Box<dyn Fn(&mut RunResult)>;

#[test]
fn a_clone_run_that_failed_or_said_too_little_is_no_clone() {
    let request = Request::new("https://github.com/owner/name", None).unwrap();
    let head = format!("room-head {} {}\n", "1".repeat(40), "2".repeat(40));
    let cases: Vec<(String, Change, &str)> = vec![
        (
            head.clone(),
            Box::new(|r: &mut RunResult| r.exit_code = Some(128)),
            "fatal: repository not found",
        ),
        (String::new(), Box::new(|_: &mut RunResult| {}), "single"),
        (
            format!("{head}{head}"),
            Box::new(|_: &mut RunResult| {}),
            "single",
        ),
        (
            "room-head 123 456\n".into(),
            Box::new(|_: &mut RunResult| {}),
            "invalid head",
        ),
        (
            head.clone(),
            Box::new(|r: &mut RunResult| r.tree_sha256 = Some("f".repeat(64))),
            "not the one",
        ),
        (
            head.clone(),
            Box::new(|r: &mut RunResult| r.tree_sha256 = None),
            "no tree",
        ),
        (
            head.clone(),
            Box::new(|r: &mut RunResult| {
                r.tree_sha256 = None;
                r.reason = Some(r#"names that differ only in case: "A" and "a""#.into());
            }),
            r#"no tree: names that differ only in case: "A" and "a""#,
        ),
    ];
    for (stdout, change, why) in cases {
        let t = room::test_dir();
        let partial = t.path().join("partial");
        let mut result = run_dir(&partial, &stdout, "fatal: repository not found\n");
        change(&mut result);
        let err = finish(&request, &result, &partial).unwrap_err().to_string();
        assert!(err.contains(why), "{why}: {err}");
        assert!(!partial.join(RECORD).exists(), "{why}");
    }
}

#[test]
fn a_repository_github_does_not_show_is_named_missing_or_private() {
    let t = room::test_dir();
    let partial = t.path().join("partial");
    let mut result = run_dir(
        &partial,
        "",
        "fatal: could not read Username for 'https://github.com': terminal prompts disabled\n",
    );
    result.exit_code = Some(128);
    let request = Request::new("https://github.com/owner/name", None).unwrap();
    let err = finish(&request, &result, &partial).unwrap_err().to_string();
    assert!(err.contains("does not exist or is private"), "{err}");
}
