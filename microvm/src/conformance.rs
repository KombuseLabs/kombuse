//! What every backend must do alike, as checks a backend's tests run
//! against it: the same suite for the fake, for Firecracker and for
//! libkrun.
//!
//! A backend's test gives a [`Harness`]: the backend, a spec it can run
//! for an [`Action`], and how such a spec takes a tree. The suite then runs
//! every check in a directory of its own and panics, with the check's name,
//! at the first that fails. The checks are:
//!
//! - the exit status comes back, and nothing else is made up beside it;
//! - standard output comes back whole and hashed;
//! - a command over its time limit is `timed-out`, with no exit status;
//! - a cancelled run is `cancelled`, cleaned up, with its result written;
//! - a tree goes in as frozen, links as links, comes back as the command
//!   left it, and the source is not touched;
//! - a spec the backend cannot run is refused before anything is made, with
//!   the missing need named;
//! - an invalid spec is refused before anything is made.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::backend::{Backend, Need, Prepared, prepare};
use crate::error::Error;
use crate::result::{Outcome, RunResult};
use crate::spec::{Spec, Tree};
use crate::tree;

/// What the command of a check does. A harness turns it into the argv of
/// a program its guest has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Ends with this status.
    Exit(i32),
    /// Writes the text and a newline to standard output, ends with 0.
    Echo(String),
    /// Waits this many milliseconds, ends with 0.
    Sleep(u64),
    /// Writes `text` to `path`, relative to the tree, ends with 0.
    Write {
        /// The relative path.
        path: String,
        /// What the file is to hold.
        text: String,
    },
}

/// A backend under test and how to make specs it can run.
pub trait Harness {
    /// The backend.
    type Backend: Backend + Sync;

    /// The backend under test.
    fn backend(&self) -> &Self::Backend;

    /// A spec the backend can run, whose command does `action` in the tree,
    /// with a time limit of `timeout_ms`.
    fn spec(&self, action: &Action, timeout_ms: u64) -> Spec;
}

/// Runs every check against `harness`, each in a new directory under
/// `scratch`.
pub async fn run_all<H: Harness>(harness: &H, scratch: &Path) {
    exit_status(harness, &scratch.join("exit")).await;
    standard_output(harness, &scratch.join("echo")).await;
    time_limit(harness, &scratch.join("timeout")).await;
    cancellation(harness, &scratch.join("cancel")).await;
    tree_in_and_out(harness, &scratch.join("tree")).await;
    refused_need(harness, &scratch.join("need")).await;
    refused_spec(harness, &scratch.join("invalid")).await;
}

async fn run<H: Harness>(harness: &H, spec: Spec, dir: &Path) -> RunResult {
    let prepared = prepare(harness.backend(), spec, dir)
        .await
        .unwrap_or_else(|err| panic!("{}: prepare: {err}", dir.display()));
    let result = prepared
        .run(std::future::pending())
        .await
        .unwrap_or_else(|err| panic!("{}: run: {err}", dir.display()));
    assert_eq!(
        RunResult::read(dir).expect("result.json is written"),
        result,
        "result.json holds what run returned"
    );
    assert_eq!(result.backend, harness.backend().id());
    result
}

/// The exit status comes back, for 0 and for another, and no signal or
/// reason is made up.
pub async fn exit_status<H: Harness>(harness: &H, dir: &Path) {
    for code in [0, 7] {
        let r = run(
            harness,
            harness.spec(&Action::Exit(code), 10_000),
            &dir.join(code.to_string()),
        )
        .await;
        assert_eq!(
            (r.outcome, r.exit_code),
            (Outcome::Exited, Some(code)),
            "exit status"
        );
        assert_eq!(
            (r.signal, r.reason.as_deref()),
            (None, None),
            "exit status: nothing made up"
        );
    }
}

/// What the command writes to standard output comes back whole, hashed.
pub async fn standard_output<H: Harness>(harness: &H, dir: &Path) {
    let spec = harness.spec(&Action::Echo("hello from the guest".into()), 10_000);
    let r = run(harness, spec, dir).await;
    let stdout = r.stdout.expect("standard output is kept");
    let bytes = std::fs::read(dir.join(&stdout.file)).expect("its file is there");
    assert_eq!(bytes, b"hello from the guest\n", "standard output");
    assert!(stdout.complete, "standard output: complete");
    assert_eq!(stdout.bytes, bytes.len() as u64);
    assert_eq!(stdout.sha256, crate::hash::sha256_bytes(&bytes));
}

/// A command over its time limit is ended by it, and has no exit status.
pub async fn time_limit<H: Harness>(harness: &H, dir: &Path) {
    let r = run(harness, harness.spec(&Action::Sleep(60_000), 300), dir).await;
    assert_eq!(r.outcome, Outcome::TimedOut, "time limit");
    assert_eq!(
        (r.exit_code, r.signal),
        (None, None),
        "time limit: no exit status"
    );
}

/// A cancelled run stops, says so, has no exit status, and writes its
/// result.
pub async fn cancellation<H: Harness>(harness: &H, dir: &Path) {
    let prepared = prepare(
        harness.backend(),
        harness.spec(&Action::Sleep(60_000), 120_000),
        dir,
    )
    .await
    .expect("cancellation: prepare");
    let started = std::time::Instant::now();
    let r = prepared
        .run(async { tokio::time::sleep(Duration::from_millis(100)).await })
        .await
        .expect("cancellation: run");
    assert_eq!(r.outcome, Outcome::Cancelled, "cancellation");
    assert_eq!(r.exit_code, None, "cancellation: no exit status");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "cancellation: stopped promptly"
    );
    assert_eq!(RunResult::read(dir).expect("cancellation: result.json"), r);
}

/// A tree goes in as it was frozen, comes back as the command left it, and
/// its source does not change.
pub async fn tree_in_and_out<H: Harness>(harness: &H, dir: &Path) {
    let source = dir.with_extension("source");
    std::fs::create_dir_all(source.join("src")).unwrap();
    std::fs::write(source.join("src/kept.txt"), "kept\n").unwrap();
    std::os::unix::fs::symlink("kept.txt", source.join("src/link")).unwrap();
    let input = tree::identify(&absolute(&source)).expect("tree: identify");
    let before = input.sha256.clone();
    let mut spec = harness.spec(
        &Action::Write {
            path: "src/new.txt".into(),
            text: "written in the guest".into(),
        },
        10_000,
    );
    spec.tree = Some(Tree {
        at: None,
        exclude: Vec::new(),
        input: Some(input),
        output: true,
    });
    let r = run(harness, spec, dir).await;
    assert_eq!(
        (r.outcome, r.exit_code),
        (Outcome::Exited, Some(0)),
        "tree: the write"
    );
    let out = dir.join("out/tree");
    assert_eq!(
        std::fs::read_to_string(out.join("src/kept.txt")).unwrap(),
        "kept\n",
        "tree: in"
    );
    assert_eq!(
        std::fs::read_to_string(out.join("src/new.txt")).unwrap(),
        "written in the guest",
        "tree: out"
    );
    assert_eq!(
        r.tree_sha256.as_deref(),
        Some(tree::digest_dir(&out).unwrap().as_str()),
        "tree: digest"
    );
    let paths: Vec<_> = r
        .tree
        .expect("tree: records")
        .into_iter()
        .map(|t| t.path)
        .collect();
    assert_eq!(
        paths,
        ["src", "src/kept.txt", "src/link", "src/new.txt"],
        "tree: records"
    );
    assert_eq!(
        std::fs::read_link(out.join("src/link")).ok().as_deref(),
        Some(Path::new("kept.txt")),
        "tree: a link comes back as a link"
    );
    assert_eq!(
        tree::digest_dir(&source).unwrap(),
        before,
        "tree: the source is untouched"
    );
    assert!(!source.join("src/new.txt").exists());
}

/// A spec the backend cannot run is refused before its run directory is
/// made, and the error names what it lacks.
pub async fn refused_need<H: Harness>(harness: &H, dir: &Path) {
    let mut spec = harness.spec(&Action::Exit(0), 10_000);
    let max = harness.backend().capabilities().max_cpus;
    spec.machine.cpus = max + 1;
    match prepare(harness.backend(), spec, dir).await {
        Err(Error::Unsupported { backend, needs }) => {
            assert_eq!(backend, harness.backend().id());
            assert_eq!(needs, [Need::Cpus(max + 1)], "refused: the need is named");
        }
        Err(other) => panic!("refused: wrong error {other}"),
        Ok(_) => panic!("refused: {} processors were accepted", max + 1),
    }
    assert!(!dir.exists(), "refused: nothing was made");
}

/// An invalid spec is refused before its run directory is made.
pub async fn refused_spec<H: Harness>(harness: &H, dir: &Path) {
    let mut spec = harness.spec(&Action::Exit(0), 10_000);
    spec.command.argv.clear();
    assert!(
        matches!(
            prepare(harness.backend(), spec, dir).await,
            Err(Error::Refused(_))
        ),
        "invalid: refused"
    );
    assert!(!dir.exists(), "invalid: nothing was made");
}

fn absolute(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).expect("the scratch directory exists")
}
