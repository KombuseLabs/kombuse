use super::*;
use microvm::backend::BackendId;
use std::process::Command;

#[test]
fn public_https_urls_across_providers_are_parsed_and_ssrf_is_refused() {
    for url in [
        "https://github.com/owner/name",
        "https://github.com/owner/name/",
        "https://github.com/owner/name.git",
        "https://github.com/owner/name.git/",
    ] {
        let repo = Repository::parse(url).unwrap();
        assert_eq!(repo.url(), "https://github.com/owner/name.git", "{url}");
        assert_eq!(repo.egress_host(), "github.com:443", "{url}");
        assert_eq!(repo.slug(), "owner-name", "{url}");
    }
    assert_eq!(
        Repository::parse("https://github.com/my-org/a.b_c-d")
            .unwrap()
            .url(),
        "https://github.com/my-org/a.b_c-d.git"
    );
    // GitLab (including nested subgroups), Codeberg, Bitbucket, self-hosted HTTPS with port.
    let gl = Repository::parse("https://gitlab.com/group/sub1/sub2/project.git").unwrap();
    assert_eq!(gl.host, "gitlab.com");
    assert_eq!(gl.port, 443);
    assert_eq!(gl.owner, "group/sub1/sub2");
    assert_eq!(gl.name, "project");
    assert_eq!(gl.url(), "https://gitlab.com/group/sub1/sub2/project.git");
    assert_eq!(gl.egress_host(), "gitlab.com:443");

    let cb = Repository::parse("https://Codeberg.ORG/user/tool/").unwrap();
    assert_eq!(cb.url(), "https://codeberg.org/user/tool.git");
    assert_eq!(cb.egress_host(), "codeberg.org:443");

    let bb = Repository::parse("https://bitbucket.org/workspace/service").unwrap();
    assert_eq!(bb.url(), "https://bitbucket.org/workspace/service.git");
    assert_eq!(bb.egress_host(), "bitbucket.org:443");

    let sh = Repository::parse("https://git.example.com:8443/team/core/lib").unwrap();
    assert_eq!(sh.port, 8443);
    assert_eq!(sh.url(), "https://git.example.com:8443/team/core/lib.git");
    assert_eq!(sh.egress_host(), "git.example.com:8443");

    for url in [
        "http://github.com/owner/name",
        "git@github.com:owner/name.git",
        "ssh://git@github.com/owner/name",
        "file:///tmp/repo",
        "https://localhost/owner/name",
        "https://git.localhost/owner/name",
        "https://git.local/owner/name",
        "https://git.internal/owner/name",
        "https://127.0.0.1/owner/name",
        "https://127.1/owner/name",
        "https://0177.0.0.1/owner/name",
        "https://0x7f.0x1/owner/name",
        "https://[::1]/owner/name",
        "https://github.com/owner",
        "https://github.com/owner/name/tree/main",
        "https://gitlab.com/group/project/-/tree/main",
        "https://gitlab.com/group/project/-/blob/main/README.md",
        "https://github.com/-owner/name",
        "https://github.com/owner/..",
        "https://gitlab.com/group/../name",
        "https://github.com/owner/na me",
        "https://github.com/owner/name?x=1",
        "https://github.com/owner/name#frag",
        "https://github.com/owner/%2e%2e",
        "https://user:token@github.com/owner/name",
        "https://user:token@gitlab.com/owner/name",
        "https://git.example.com:0/owner/name",
        "https://git.example.com:0443/owner/name",
        "https://git.example.com:99999/owner/name",
    ] {
        assert!(Repository::parse(url).is_err(), "should reject {url}");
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
            path: None,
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

#[test]
fn repo_specs_and_multi_requests_validate_paths_collisions_and_egress() {
    let a = parse_repo_spec("https://github.com/acme/api@main").unwrap();
    assert_eq!(a.repository.url(), "https://github.com/acme/api.git");
    assert_eq!(a.reference.as_deref(), Some("main"));
    assert_eq!(a.path, None);

    let b = parse_repo_spec("https://gitlab.com/acme/platform/web@v2.0=services/web").unwrap();
    assert_eq!(
        b.repository.url(),
        "https://gitlab.com/acme/platform/web.git"
    );
    assert_eq!(b.reference.as_deref(), Some("v2.0"));
    assert_eq!(b.path.as_deref(), Some("services/web"));

    let multi =
        MultiRequest::new(vec![a.clone(), b.clone()], &["cdn.example.org:443".into()]).unwrap();
    assert!(!multi.is_single_root());
    assert_eq!(multi.repos[0].path.as_deref(), Some("api"));
    assert_eq!(multi.repos[1].path.as_deref(), Some("services/web"));
    assert_eq!(
        multi.egress_hosts(),
        vec!["cdn.example.org:443", "github.com:443", "gitlab.com:443"]
    );
    let mspec = multi_spec(&multi, spec_image());
    mspec.validate().unwrap();
    assert_eq!(
        mspec.ways_out.egress.as_ref().unwrap().allow,
        vec!["cdn.example.org:443", "github.com:443", "gitlab.com:443"]
    );

    // Single repo without path stays root mode.
    let single = MultiRequest::new(vec![a.clone()], &[]).unwrap();
    assert!(single.is_single_root());
    assert_eq!(single.repos[0].path, None);

    // Colliding default names refused.
    let dup = parse_repo_spec("https://gitlab.com/other/api").unwrap();
    assert!(MultiRequest::new(vec![a.clone(), dup], &[]).is_err());

    // Overlapping ancestor/descendant paths refused.
    let child = parse_repo_spec("https://codeberg.org/other/sub=api/sub").unwrap();
    assert!(MultiRequest::new(vec![a.clone(), child], &[]).is_err());

    // Excluded import directory names (like `build` or `target`) refused unless aliased.
    let excluded = parse_repo_spec("https://github.com/acme/build").unwrap();
    assert!(MultiRequest::new(vec![a.clone(), excluded], &[]).is_err());
    let aliased = parse_repo_spec("https://github.com/acme/build=build-repo").unwrap();
    assert!(MultiRequest::new(vec![a, aliased], &[]).is_ok());

    // Malformed specs refused.
    for bad in [
        "https://user:pass@github.com/a/b",
        "https://github.com/a/b=dir@ref",
        "https://github.com/a/b@r1@r2",
        "https://github.com/a/b=d1=d2",
        "https://github.com/a/b=../escape",
        "https://github.com/a/b=.git",
        "https://github.com/a/b=target",
    ] {
        assert!(parse_repo_spec(bad).is_err(), "should reject {bad}");
    }
}

#[test]
fn multi_script_clones_multiple_repos_into_subdirectories_without_hooks() {
    let t = tempfile::tempdir().unwrap();
    let t = t.path();
    let (repo_a, first_a, second_a) = upstream(t);
    let repo_b = t.join("upstream-b");
    fs::create_dir(&repo_b).unwrap();
    ok(git(&repo_b, t).args(["-c", "init.defaultBranch=main", "init", "-q"]));
    fs::write(repo_b.join("LIB.txt"), "beta\n").unwrap();
    ok(git(&repo_b, t).args(["add", "."]));
    ok(git(&repo_b, t).args(["commit", "-q", "-m", "init b"]));
    let head_b = ok(git(&repo_b, t).args(["rev-parse", "HEAD"]))
        .trim()
        .to_string();

    let base = t.join("tree");
    let mut cmd = Command::new("sh");
    cmd.current_dir(t)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", t)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
        .env("GIT_CONFIG_VALUE_0", "always")
        .args([
            "-c",
            MULTI_SCRIPT,
            "room-clone-multi",
            base.to_str().unwrap(),
            &format!("file://{}", repo_a.display()),
            "v1",
            "api",
            &format!("file://{}", repo_b.display()),
            "HEAD",
            "services/lib",
        ]);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    let tree_a = ok(git(&base.join("api"), t).args(["rev-parse", "HEAD^{tree}"]));
    let tree_b = ok(git(&base.join("services/lib"), t).args(["rev-parse", "HEAD^{tree}"]));
    assert_eq!(
        lines[0],
        format!("room-repo-head 0 {first_a} {}", tree_a.trim())
    );
    assert_eq!(
        lines[1],
        format!("room-repo-head 1 {head_b} {}", tree_b.trim())
    );
    assert_ne!(first_a, second_a);
    assert_eq!(
        fs::read_to_string(base.join("api/README.md")).unwrap(),
        "one\n"
    );
    assert_eq!(
        fs::read_to_string(base.join("services/lib/LIB.txt")).unwrap(),
        "beta\n"
    );
    assert!(!base.join("api/.git/hooks").exists());
    assert!(!base.join("services/lib/.git/hooks").exists());
}

#[test]
fn finish_multi_records_and_reads_back_room_clone_2_and_promotes_room_clone_1() {
    let t = room::test_dir();
    let partial = t.path().join(".multi.partial");
    let out = partial.join("run/out");
    for sub in ["api", "web"] {
        fs::create_dir_all(out.join("tree").join(sub).join(".git/objects")).unwrap();
        fs::write(out.join("tree").join(sub).join(".git/HEAD"), "1111\n").unwrap();
        fs::write(out.join("tree").join(sub).join("README.md"), sub).unwrap();
    }
    let (c0, t0, c1, t1) = (
        "1".repeat(40),
        "2".repeat(40),
        "3".repeat(40),
        "4".repeat(40),
    );
    fs::write(
        out.join("stdout"),
        format!("room-repo-head 0 {c0} {t0}\nroom-repo-head 1 {c1} {t1}\n"),
    )
    .unwrap();
    fs::write(out.join("stderr"), "").unwrap();
    let mut result = RunResult::new(BackendId::Firecracker, Outcome::Exited);
    result.exit_code = Some(0);
    result.tree_sha256 = Some(microvm::tree::identify(&out.join("tree")).unwrap().sha256);

    let req = MultiRequest::new(
        vec![
            parse_repo_spec("https://github.com/acme/api@main").unwrap(),
            parse_repo_spec("https://gitlab.com/acme/sub/web@v1").unwrap(),
        ],
        &[],
    )
    .unwrap();
    let record = finish_multi(&req, &result, &partial).unwrap();
    assert_eq!(record.format, MULTI_FORMAT);
    assert_eq!(record.repos.len(), 2);
    assert_eq!(record.repos[0].origin.path.as_deref(), Some("api"));
    assert_eq!(record.repos[1].origin.path.as_deref(), Some("web"));
    let dest = t.path().join("multi");
    fs::rename(&partial, &dest).unwrap();
    let read = MultiClone::read(&dest).unwrap();
    assert_eq!(read.record, record);
    assert!(!read.is_single_root());

    // Tampering fails read-back.
    fs::write(read.tree().join("api/README.md"), "tampered").unwrap();
    assert!(MultiClone::read(&dest).is_err());

    // Also verify MultiClone::read promotes a room-clone/1 directory.
    let single_partial = t.path().join(".single.partial");
    let sres = run_dir(&single_partial, &format!("room-head {c0} {t0}\n"), "");
    let sreq = Request::new("https://github.com/acme/api", None).unwrap();
    finish(&sreq, &sres, &single_partial).unwrap();
    let sdest = t.path().join("single");
    fs::rename(&single_partial, &sdest).unwrap();
    let promoted = MultiClone::read(&sdest).unwrap();
    assert!(promoted.is_single_root());
    assert_eq!(promoted.record.repos[0].origin.commit, c0);
}

#[test]
fn sync_script_produces_sanitized_pack_that_updates_shallow_and_full_workspaces() {
    let t = tempfile::tempdir().unwrap();
    let t = t.path();
    let (repo, first, second) = upstream(t);
    let url = format!("file://{}", repo.display());

    // Add a third commit on a feature branch to test shallow jump across history.
    ok(git(&repo, t).args(["checkout", "-q", "-b", "feature/sync"]));
    fs::write(repo.join("README.md"), "three\n").unwrap();
    ok(git(&repo, t).args(["commit", "-q", "-am", "three"]));
    let third = ok(git(&repo, t).args(["rev-parse", "HEAD"]))
        .trim()
        .to_string();
    ok(git(&repo, t).args(["checkout", "-q", "main"]));

    // Run SYNC_SCRIPT for shallow depth=1 on feature/sync.
    let out_dir = t.join("sync-out");
    let run_sync = |reference: &str, depth: &str, dest: &Path, allow_file: bool| {
        let mut c = Command::new("sh");
        c.current_dir(t)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", t)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                SYNC_SCRIPT,
                "room-sync",
                &url,
                reference,
                depth,
                dest.to_str().unwrap(),
            ]);
        if allow_file {
            c.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
                .env("GIT_CONFIG_VALUE_0", "always");
        }
        c.output().unwrap()
    };

    // file:// refused unless explicitly allowed.
    let refused = run_sync("feature/sync", "1", &t.join("refused"), false);
    assert!(!refused.status.success());

    let out = run_sync("feature/sync", "1", &out_dir, true);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let archive = out_dir.join(SYNC_ARCHIVE);
    assert!(archive.is_file());

    // Extract and inspect sanitized bare repo: no hooks/, minimal config.
    let extracted = t.join("extracted");
    fs::create_dir(&extracted).unwrap();
    let tar_ok = Command::new("tar")
        .args([
            "-xf",
            archive.to_str().unwrap(),
            "-C",
            extracted.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(tar_ok.success());
    assert!(!extracted.join("fetch.git/hooks").exists());
    let cfg = fs::read_to_string(extracted.join("fetch.git/config")).unwrap();
    assert!(cfg.contains("bare = true") && !cfg.contains("origin"));

    // Apply into a shallow workspace initially at `first`.
    let ws = t.join("ws-shallow");
    let clone_out = script(t, &url, &first, &ws, true);
    assert!(clone_out.status.success());
    ok(git(&ws, t).args([
        "-c",
        "transfer.fsckObjects=true",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.file.allow=always",
        "fetch",
        "-q",
        "--update-shallow",
        "--no-tags",
        &format!("file://{}", extracted.join("fetch.git").display()),
        "+refs/kai/sync:refs/kai/sync",
    ]));
    ok(git(&ws, t).args(["checkout", "-q", "--detach", "refs/kai/sync"]));
    assert_eq!(ok(git(&ws, t).args(["rev-parse", "HEAD"])).trim(), third);
    assert_eq!(fs::read_to_string(ws.join("README.md")).unwrap(), "three\n");
    ok(git(&ws, t).args(["fsck", "--no-progress", "--connectivity-only"]));

    // Also test finish_sync + SyncPack::read round-trip and tamper check.
    let partial = t.join(".sync.partial");
    let run_out = partial.join("run/out");
    fs::create_dir_all(run_out.join("tree")).unwrap();
    fs::copy(&archive, run_out.join("tree").join(SYNC_ARCHIVE)).unwrap();
    fs::write(run_out.join("stdout"), &stdout).unwrap();
    fs::write(run_out.join("stderr"), "").unwrap();
    let mut res = RunResult::new(BackendId::Firecracker, Outcome::Exited);
    res.exit_code = Some(0);
    res.tree_sha256 = Some(
        microvm::tree::identify(&run_out.join("tree"))
            .unwrap()
            .sha256,
    );
    let sreq = SyncRequest::new("https://gitlab.com/acme/sub/repo", Some("feature/sync")).unwrap();
    let sspec = sync_spec(&sreq, spec_image());
    sspec.validate().unwrap();
    assert_eq!(
        sspec.ways_out.egress.as_ref().unwrap().allow,
        vec!["gitlab.com:443"]
    );
    let record = finish_sync(&sreq, &res, &partial).unwrap();
    assert_eq!(record.format, SYNC_FORMAT);
    assert_eq!(record.origin.commit, third);
    assert_ne!(second, third);
    let pack_dir = t.join("sync-pack");
    fs::rename(&partial, &pack_dir).unwrap();
    let pack = SyncPack::read(&pack_dir).unwrap();
    assert_eq!(pack.record, record);
    fs::write(pack.archive(), b"corrupted").unwrap();
    assert!(SyncPack::read(&pack_dir).is_err());
}

#[test]
fn sync_script_peels_annotated_tag_to_commit_oid() {
    let dir = room::test_dir();
    let t = dir.path();
    let repo = t.join("repo");
    fs::create_dir(&repo).unwrap();
    ok(git(&repo, t).args(["init", "-q", "-b", "main"]));
    fs::write(repo.join("README.md"), "release v1\n").unwrap();
    ok(git(&repo, t).args(["add", "README.md"]));
    ok(git(&repo, t).args(["commit", "-q", "-m", "release commit"]));
    let commit_oid = ok(git(&repo, t).args(["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    let tree_oid = ok(git(&repo, t).args(["rev-parse", "HEAD^{tree}"]))
        .trim()
        .to_owned();
    ok(git(&repo, t).args(["tag", "-a", "v1", "-m", "annotated v1 tag"]));
    let tag_oid = ok(git(&repo, t).args(["rev-parse", "refs/tags/v1"]))
        .trim()
        .to_owned();
    assert_ne!(
        tag_oid, commit_oid,
        "annotated tag OID must differ from commit OID"
    );

    let url = format!("file://{}", repo.display());
    let sync_out = t.join("sync-out");
    let out = Command::new("/bin/sh")
        .args([
            "-c",
            &SYNC_SCRIPT.replace("protocol.https.allow=always", "protocol.file.allow=always"),
            "room-sync",
            &url,
            "v1",
            "1",
            sync_out.to_str().unwrap(),
        ])
        .env("HOME", t)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let head_line = stdout
        .lines()
        .find_map(|l| l.strip_prefix("room-head "))
        .expect("room-head line");
    assert_eq!(head_line, format!("{commit_oid} {tree_oid}"));
}
