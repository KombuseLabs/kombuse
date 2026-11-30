//! A stand-in for libkrun that boots nothing, for tests of a frozen copy:
//! it says it is libkrun (the backend a copy's runtime names), records
//! every spec it is given, answers the readiness probe as sshd would,
//! keeps an upper layer where asked, and gives back a tree where asked, as
//! a copy of the tree it was told to hold. It reads no pinned file.
use microvm::backend::{Backend, BackendId, Capabilities, Control, Prepared};
use microvm::result::Outcome;
use microvm::spec::{Root, Spec};
use microvm::{RunDir, RunResult};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt as _;

/// The stand-in.
#[derive(Clone)]
pub struct StandIn {
    /// Every spec given to it, in order.
    pub specs: Arc<Mutex<Vec<Spec>>>,
    /// The tree it gives back where a run asks for one.
    pub tree: PathBuf,
}

impl StandIn {
    /// A stand-in that gives back `tree`.
    pub fn new(tree: &Path) -> StandIn {
        StandIn {
            specs: Arc::default(),
            tree: tree.to_path_buf(),
        }
    }
}

/// One run it made ready.
pub struct Run {
    spec: Spec,
    dir: PathBuf,
    tree: PathBuf,
}

impl Backend for StandIn {
    type Prepared = Run;
    fn id(&self) -> BackendId {
        BackendId::Libkrun
    }
    fn capabilities(&self) -> Capabilities {
        let mut c = Capabilities::none();
        c.max_cpus = 8;
        c.max_memory_mib = 8192;
        c.max_timeout_ms = 86_400_000;
        c.image_root = true;
        c.layers = true;
        c.keep_upper = true;
        c.files_root = true;
        c.guest_files = true;
        c.tree_in = true;
        c.tree_out = true;
        c.user = true;
        c.ports = true;
        c.incoming_ports = true;
        c.merge_layers = true;
        c.egress = true;
        c
    }
    async fn prepare(&self, spec: Spec, dir: RunDir) -> microvm::Result<Run> {
        self.specs.lock().unwrap().push(spec.clone());
        Ok(Run {
            spec,
            dir: dir.path().to_path_buf(),
            tree: self.tree.clone(),
        })
    }
}

impl Prepared for Run {
    async fn run_control(
        self,
        control: Control<impl Future<Output = ()> + Send, impl Future<Output = ()> + Send>,
    ) -> microvm::Result<RunResult> {
        let mut r = RunResult::new(BackendId::Libkrun, Outcome::Exited);
        r.exit_code = Some(0);
        if let Some(port) = self.spec.ways_in.first() {
            let (_socket, listener) = microvm::socket::Socket::bind(&port.from).unwrap();
            let listener = tokio::net::UnixListener::from_std(listener).unwrap();
            let serve = async {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let _ = stream.write_all(b"SSH-2.0-standin\r\n").await;
                }
            };
            tokio::select! {
                () = control.cancel => {
                    r.outcome = Outcome::Cancelled;
                    r.exit_code = None;
                    return Ok(r);
                }
                () = control.stop => {
                    r.outcome = Outcome::Stopped;
                    r.exit_code = None;
                }
                () = serve => unreachable!(),
            }
        }
        if let Root::Image {
            keep_upper: Some(path),
            ..
        } = &self.spec.root
        {
            std::fs::write(path, format!("state {:?}", self.spec.kind)).unwrap();
            r.kept_upper = Some(true);
        }
        if self.spec.tree.as_ref().is_some_and(|t| t.output) {
            let out = self.dir.join("out/tree");
            copy(&self.tree, &out);
            r.tree_sha256 = Some(microvm::tree::identify(&out).unwrap().sha256);
        }
        Ok(r)
    }
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}
