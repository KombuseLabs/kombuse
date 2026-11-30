//! A backend that boots nothing, for tests: it does on the host what a
//! guest would, for a handful of commands, so that callers and the
//! `conformance` suite can be checked without KVM.
//!
//! Its commands are those the conformance suite's actions need:
//!
//! | argv | what it does |
//! | --- | --- |
//! | `exit N` | ends with status N |
//! | `signal N` | ends by signal N |
//! | `echo TEXT...` | writes the words and a newline to standard output, ends with 0 |
//! | `sleep MS` | waits MS milliseconds, ends with 0 |
//! | `write PATH TEXT` | writes TEXT to PATH in the tree, ends with 0 |
//!
//! Anything else ends with status 127, as a program that is not there
//! does. The fake reads no pinned file; it says what it can do as it is
//! told to.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::backend::{Backend, BackendId, Capabilities, Prepared};
use crate::error::{At as _, Result};
use crate::result::{Outcome, RunResult, Stream};
use crate::spec::Spec;
use crate::{RunDir, file, hash, tree};

/// The fake backend.
#[derive(Clone, Debug)]
pub struct Fake {
    capabilities: Capabilities,
}

impl Fake {
    /// A fake that says it can do `capabilities`.
    pub fn new(capabilities: Capabilities) -> Fake {
        Fake { capabilities }
    }

    /// Everything, with up to 8 processors, 8 GiB and an hour.
    pub fn capable() -> Fake {
        Fake::new(Capabilities {
            max_cpus: 8,
            max_memory_mib: 8192,
            max_timeout_ms: 3_600_000,
            image_root: true,
            layers: true,
            keep_upper: true,
            files_root: true,
            guest_files: true,
            tree_in: true,
            tree_out: true,
            user: true,
            ports: true,
            egress: true,
            ..Capabilities::none()
        })
    }
}

/// A run the fake made ready: its tree is frozen into `tree/` of the run
/// directory, where its commands work.
pub struct FakeRun {
    spec: Spec,
    dir: PathBuf,
}

impl Backend for Fake {
    type Prepared = FakeRun;

    fn id(&self) -> BackendId {
        BackendId::Fake
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    async fn prepare(&self, spec: Spec, dir: RunDir) -> Result<FakeRun> {
        let dir = dir.path().to_path_buf();
        let work = dir.join("tree");
        match spec.tree.as_ref().and_then(|t| t.input.as_ref()) {
            Some(input) => {
                input.freeze(&work)?;
            }
            None => std::fs::create_dir(&work).at(&work)?,
        }
        Ok(FakeRun { spec, dir })
    }
}

enum Ended {
    Exit(i32),
    Signal(i32),
    TimedOut,
    Stopped,
}

impl Prepared for FakeRun {
    async fn run_control(
        self,
        control: crate::backend::Control<
            impl std::future::Future<Output = ()> + Send,
            impl std::future::Future<Output = ()> + Send,
        >,
    ) -> Result<RunResult> {
        let started = Instant::now();
        let limit = Duration::from_millis(self.spec.command.timeout_ms);
        let out = self.dir.join("out");
        std::fs::create_dir(&out).at(&out)?;
        let mut stdout = Vec::new();
        let work = self.dir.join("tree");
        let ended = tokio::select! {
            biased;
            () = control.cancel => None,
            () = control.stop => Some(Ended::Stopped),
            ended = tokio::time::timeout(limit, act(&self.spec.command.argv, &work, &mut stdout)) => {
                Some(match ended {
                    Ok(ended) => ended?,
                    Err(_) => Ended::TimedOut,
                })
            }
        };
        let mut result = RunResult::new(BackendId::Fake, Outcome::Cancelled);
        result.wall_ms = Some(started.elapsed().as_millis() as u64);
        if let Some(ended) = ended {
            result.outcome = match ended {
                Ended::Exit(code) => {
                    result.exit_code = Some(code);
                    result.command_ms = result.wall_ms;
                    Outcome::Exited
                }
                Ended::Signal(signal) => {
                    result.signal = Some(signal);
                    Outcome::Signalled
                }
                Ended::TimedOut => Outcome::TimedOut,
                Ended::Stopped => Outcome::Stopped,
            };
            result.stdout = Some(stream(&out, "stdout", &stdout)?);
            result.stderr = Some(stream(&out, "stderr", b"")?);
            if self.spec.tree.as_ref().is_some_and(|t| t.output) {
                let (records, sha256) = tree::export(&self.dir.join("tree"), &out.join("tree"))?;
                result.tree = Some(records);
                result.tree_sha256 = Some(sha256);
            }
        }
        result.write(&self.dir)?;
        Ok(result)
    }
}

async fn act(argv: &[String], work: &Path, stdout: &mut Vec<u8>) -> Result<Ended> {
    let number = |s: Option<&String>| s.and_then(|s| s.parse::<i64>().ok());
    Ok(match (argv[0].as_str(), number(argv.get(1))) {
        ("exit", Some(code)) => Ended::Exit(code as i32),
        ("signal", Some(signal)) => Ended::Signal(signal as i32),
        ("sleep", Some(ms)) if ms >= 0 => {
            tokio::time::sleep(Duration::from_millis(ms as u64)).await;
            Ended::Exit(0)
        }
        ("echo", _) => {
            stdout.extend_from_slice(argv[1..].join(" ").as_bytes());
            stdout.push(b'\n');
            Ended::Exit(0)
        }
        ("write", _) if argv.len() == 3 && tree::safe_path(&argv[1]) => {
            let path = work.join(&argv[1]);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).at(parent)?;
            }
            std::fs::write(&path, &argv[2]).at(&path)?;
            Ended::Exit(0)
        }
        _ => Ended::Exit(127),
    })
}

fn stream(out: &Path, name: &str, bytes: &[u8]) -> Result<Stream> {
    file::write_new(&out.join(name), bytes, 0o644)?;
    Ok(Stream {
        file: format!("out/{name}"),
        bytes: bytes.len() as u64,
        sha256: hash::sha256_bytes(bytes),
        complete: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Artifact;
    use crate::conformance::{Action, Harness, run_all};
    use crate::spec::{Machine, Root};

    struct Fakes(Fake);

    impl Harness for Fakes {
        type Backend = Fake;

        fn backend(&self) -> &Fake {
            &self.0
        }

        fn spec(&self, action: &Action, timeout_ms: u64) -> Spec {
            let argv: Vec<String> = match action {
                Action::Exit(code) => vec!["exit".into(), code.to_string()],
                Action::Echo(text) => vec!["echo".into(), text.clone()],
                Action::Sleep(ms) => vec!["sleep".into(), ms.to_string()],
                Action::Write { path, text } => vec!["write".into(), path.clone(), text.clone()],
            };
            let image = Artifact {
                path: "/fake/image".into(),
                version: None,
                sha256: "0".repeat(64),
            };
            Spec::new(
                Machine {
                    cpus: 1,
                    memory_mib: 256,
                },
                Root::Image {
                    image,
                    layers: vec![],
                    keep_upper: None,
                },
                argv,
                "/tree",
                timeout_ms,
            )
        }
    }

    #[tokio::test]
    async fn the_fake_passes_the_conformance_suite() {
        let scratch = tempfile::tempdir().unwrap();
        run_all(&Fakes(Fake::capable()), scratch.path()).await;
    }

    #[tokio::test]
    async fn an_unknown_program_ends_as_one_that_is_not_there() {
        let scratch = tempfile::tempdir().unwrap();
        let harness = Fakes(Fake::capable());
        let mut spec = harness.spec(&Action::Exit(0), 1000);
        spec.command.argv = vec!["/bin/missing".into()];
        let dir = scratch.path().join("run");
        let r = crate::backend::prepare(harness.backend(), spec, &dir)
            .await
            .unwrap()
            .run(std::future::pending())
            .await
            .unwrap();
        assert_eq!((r.outcome, r.exit_code), (Outcome::Exited, Some(127)));
    }
}
