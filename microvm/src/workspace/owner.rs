use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::os::unix::fs::FileTypeExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use microvm::backend::{Backend, Control, Prepared};
use microvm::result::Outcome;
use microvm::spec::{PortIn, Root, Spec, Tree};
use microvm::{Artifact, RunResult};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, watch};

use crate::workspace::store::{self, Lock, inspect, publish, update};
use crate::workspace::{
    Creation, FORMAT, Phase, Profile, Receipt, Request, Session, Snapshot, endpoint,
};

/// Import a project into a new immutable initial state. A failed import cannot
/// produce a ready workspace. Failed creation records remain inspectable.
pub async fn create<B: Backend + Sync>(
    backend: &B,
    directory: &Path,
    input: Creation,
    request: &Request,
    cancel: impl Future<Output = ()> + Send,
) -> Result<Receipt> {
    request.validate()?;
    input.profile.validate()?;
    check_backend(backend, &input.profile)?;
    ensure!(
        request.expected_revision == 0,
        "creation expects revision zero"
    );
    let creation_sha256 = microvm::hash::sha256_bytes(&serde_json::to_vec(&input)?);
    if directory.exists() {
        let s = inspect(directory)?;
        ensure!(
            s.creation_sha256 == creation_sha256,
            "creation input differs from existing workspace"
        );
        return s
            .replay("create", request)?
            .context("workspace already exists");
    }
    ensure!(
        directory.is_absolute()
            && directory
                .parent()
                .is_some_and(|p| std::fs::canonicalize(p).is_ok_and(|v| v == p)),
        "workspace parent must exist without symlinks"
    );
    store::mkdir(directory)?;
    let _owner = Lock::acquire(directory, "owner.lock")?;
    store::mkdir(&directory.join("states"))?;
    store::mkdir(&directory.join("sessions"))?;
    store::mkdir(&directory.join("captures"))?;
    let mut s = Snapshot {
        format: FORMAT.into(),
        creation_sha256,
        profile: input.profile,
        head: None,
        revision: 1,
        generation: 0,
        phase: Phase::Starting,
        error: None,
        receipts: BTreeMap::new(),
        pending: BTreeMap::new(),
    };
    s.admit("create", request);
    {
        let _state = Lock::acquire(directory, "state.lock")?;
        publish(directory, &s)?;
    }
    let dir = store::session_dir(directory, 0);
    store::mkdir(&dir)?;
    let upper = dir.join("upper.ext4");
    let mut spec = maintenance(&s.profile, None);
    spec.tree = Some(Tree {
        input: Some(input.tree),
        output: false,
        at: Some(s.profile.project_path.clone()),
        exclude: vec![],
    });
    set_output(&mut spec, &upper);
    let result = async {
        let p = microvm::backend::prepare(backend, spec, &dir.join("import")).await?;
        let r = p.run(cancel).await?;
        ensure!(publishable(&r), "import failed: {:?}", r.outcome);
        store::install(directory, &upper)
    }
    .await;
    finish(directory, 0, result, Some(&request.id))
        .map(|r| r.expect("creation has a pending request"))
}

fn check_backend<B: Backend>(backend: &B, profile: &Profile) -> Result<()> {
    if let Some(runtime) = &profile.runtime {
        ensure!(
            runtime.backend == backend.id(),
            "backend differs from frozen runtime"
        );
    }
    Ok(())
}

fn maintenance(profile: &Profile, head: Option<&Artifact>) -> Spec {
    let mut spec = profile.session.clone();
    spec.command = profile.import.clone();
    spec.command.timeout_ms = profile.maintenance_ms;
    spec.files.clear();
    spec.directories.clear();
    spec.ways_out = Default::default();
    spec.ways_in.clear();
    if let (Root::Image { layers, .. }, Some(head)) = (&mut spec.root, head) {
        layers.push(head.clone());
    }
    spec
}
fn set_output(spec: &mut Spec, output: &Path) {
    if let Root::Image { keep_upper, .. } = &mut spec.root {
        *keep_upper = Some(output.into());
    }
}
fn publishable(result: &RunResult) -> bool {
    result.kept_upper == Some(true)
        && (result.outcome == Outcome::Stopped
            || (result.outcome == Outcome::Exited && result.exit_code == Some(0)))
}

fn finish(
    directory: &Path,
    generation: u64,
    result: Result<Artifact>,
    request_id: Option<&str>,
) -> Result<Option<Receipt>> {
    let (head, error) = match result {
        Ok(head) => (Some(head), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    let receipt = update(directory, generation, |s| {
        s.phase = Phase::Stopped;
        s.error = error.clone();
        if let Some(head) = head {
            s.head = Some(head);
        }
        let ids: Vec<_> = s.pending.keys().cloned().collect();
        for id in ids {
            s.finish(&id, error.clone())?;
        }
        Ok(request_id.and_then(|id| s.receipts.get(id).cloned()))
    })?;
    let s = inspect(directory)?;
    store::cleanup(directory, &s)?;
    Ok(receipt)
}

/// Own one generation until it stops or fails. The caller may detach the
/// process, but must keep this future alive. Cancellation never checks in.
pub async fn own<B: Backend + Sync>(
    backend: &B,
    directory: &Path,
    request: &Request,
    cancel: impl Future<Output = ()> + Send,
) -> Result<Receipt> {
    own_session(backend, directory, request, &Session::default(), cancel).await
}

/// [`own`] with inputs of this generation only: ways out and guest files
/// added to the profile's session, never written to the snapshot.
pub async fn own_session<B: Backend + Sync>(
    backend: &B,
    directory: &Path,
    request: &Request,
    session: &Session,
    cancel: impl Future<Output = ()> + Send,
) -> Result<Receipt> {
    let _owner = Lock::acquire(directory, "owner.lock")?;
    let s = {
        let _state = Lock::acquire(directory, "state.lock")?;
        let mut s = inspect(directory)?;
        check_backend(backend, &s.profile)?;
        if let Some(r) = s.replay("start", request)? {
            return Ok(r);
        }
        ensure!(
            s.phase == Phase::Stopped && s.head.is_some(),
            "workspace needs a stopped, initialized head"
        );
        ensure!(
            s.receipts.len() + s.pending.len() + 2 <= crate::workspace::MAX_RECEIPTS,
            "request ledger has no reserved stop slot"
        );
        s.generation = s
            .generation
            .checked_add(1)
            .context("generation exhausted")?;
        s.revision = s.revision.checked_add(1).context("revision exhausted")?;
        s.phase = Phase::Starting;
        s.error = None;
        s.admit("start", request);
        publish(directory, &s)?;
        s
    };
    let generation = s.generation;
    let operation = async {
        let dir = store::session_dir(directory, generation);
        store::mkdir(&dir)?;
        let control_path = directory.join("control.sock");
        if let Ok(m) = fs::symlink_metadata(&control_path) {
            ensure!(m.file_type().is_socket(), "control path is not a socket");
            fs::remove_file(&control_path)?;
        }
        let (_socket, listener) = microvm::socket::Socket::bind(&control_path)?;
        let listener = UnixListener::from_std(listener)?;
        let upper = dir.join("upper.ext4");
        let mut spec = s.profile.session.clone();
        if let Root::Image { layers, .. } = &mut spec.root { layers.push(s.head.clone().context("missing head")?); }
        set_output(&mut spec, &upper);
        spec.ways_in.push(PortIn { guest: s.profile.readiness.port, from: endpoint(directory, generation) });
        for port in &s.profile.incoming_ports {
            spec.ways_in.push(PortIn { guest: *port, from: crate::workspace::service_endpoint(directory, generation, *port) });
        }
        session.apply(&mut spec)?;
        let prepared = microvm::backend::prepare(backend, spec, &dir.join("run")).await?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let run = prepared.run_control(Control { stop: signal(stop_rx), cancel: signal(cancel_rx) });
        tokio::pin!(run);
        tokio::pin!(cancel);
        let ready_path = endpoint(directory, generation);
        let readiness = ready(&ready_path, &s.profile.readiness);
        tokio::pin!(readiness);
        let mut was_ready = false;
        let mut ending = false;
        let mut waiting: Vec<(String, UnixStream)> = vec![];
        // Read each accepted control peer on its own bounded task so a stalled
        // same-UID peer cannot hold the select loop (delaying readiness,
        // cancel, run exit, or a genuine stop) for its read timeout.
        const CONTROL_CONCURRENCY: usize = 16;
        let (control_tx, mut control_rx) =
            mpsc::channel::<(UnixStream, std::result::Result<Request, String>)>(CONTROL_CONCURRENCY);
        let control_permits = Arc::new(Semaphore::new(CONTROL_CONCURRENCY));
        let result = loop {
            tokio::select! {
                biased;
                () = &mut cancel, if !ending => {
                    ending = true;
                    let _ = cancel_tx.send(true);
                }
                accepted = listener.accept(), if !ending => {
                    let (stream, _) = match accepted { Ok(v) => v, Err(_) => { let _ = cancel_tx.send(true); ending = true; continue; } };
                    let Ok(permit) = Arc::clone(&control_permits).try_acquire_owned() else {
                        send_answer(stream, Err("control socket busy".to_string()));
                        continue;
                    };
                    let peer_ok = stream.peer_cred().is_ok_and(|c| c.uid() == unsafe { libc::geteuid() });
                    let tx = control_tx.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let mut stream = stream;
                        let result = if peer_ok {
                            receive::<Request>(&mut stream).await.map_err(|e| e.to_string())
                        } else {
                            Err("control peer is not the workspace owner".to_string())
                        };
                        let _ = tx.send((stream, result)).await;
                    });
                }
                incoming = control_rx.recv(), if !ending => {
                    let Some((stream, incoming)) = incoming else { continue };
                    let incoming = match incoming {
                        Ok(r) => r,
                        Err(e) => { send_answer(stream, Err(e)); continue; }
                    };
                    let current = match inspect(directory) {
                        Ok(v) => v,
                        Err(e) => { send_answer(stream, Err(e.to_string())); let _ = cancel_tx.send(true); ending = true; continue; }
                    };
                    match current.replay("stop", &incoming) {
                        Ok(Some(r)) => { send_answer(stream, Ok(r)); continue; }
                        Err(e) => { send_answer(stream, Err(e.to_string())); continue; }
                        Ok(None) => {}
                    }
                    let admitted = update(directory, generation, |s| { s.phase = Phase::Stopping; s.admit("stop", &incoming); Ok(()) });
                    if let Err(e) = admitted {
                        send_answer(stream, Err(e.to_string()));
                        let _ = cancel_tx.send(true);
                    } else {
                        waiting.push((incoming.id, stream));
                        if was_ready { let _ = stop_tx.send(true); } else { let _ = cancel_tx.send(true); }
                    }
                    ending = true;
                }
                result = &mut run => break result,
                check = &mut readiness, if !was_ready && !ending => {
                    if let Err(e) = check {
                        let _ = cancel_tx.send(true);
                        let _ = (&mut run).await;
                        return Err(e);
                    }
                    let saved = update(directory, generation, |s| {
                        s.phase = Phase::Ready;
                        s.finish(&request.id, None)?;
                        Ok(())
                    });
                    if let Err(e) = saved {
                        let _ = cancel_tx.send(true);
                        let _ = (&mut run).await;
                        return Err(e);
                    }
                    was_ready = true;
                }
            }
        };
        // Keep control responses open through merge/publication. Failure to
        // deliver a response does not undo a receipt already in the snapshot.
        let check_in = async {
            let r = result?;
            ensure!(was_ready && publishable(&r), "session did not produce a ready, clean state: {:?}", r.outcome);
            update(directory, generation, |s| { s.phase = Phase::Stopping; Ok(()) })?;
            let merged = dir.join("merged.ext4");
            let mut root = s.profile.session.root.clone();
            if let Root::Image { layers, keep_upper, .. } = &mut root {
                // Only the state's base: layers given anew each session
                // are left out (Profile::base_layers).
                if let Some(base) = s.profile.base_layers {
                    layers.truncate(base);
                }
                layers.push(s.head.clone().context("missing head")?);
                layers.push(Artifact { path: upper.clone(), sha256: microvm::hash::sha256_file(&upper)?, version: None });
                *keep_upper = Some(merged.clone());
            }
            let mut merge = Spec::merge(s.profile.session.machine, root, s.profile.maintenance_ms);
            // The check-in is the session's still: the same owner.
            merge.owner = session.owner.clone().or_else(|| s.profile.session.owner.clone());
            let p = microvm::backend::prepare(backend, merge, &dir.join("merge")).await?;
            let result = p.run(&mut cancel).await?;
            ensure!(publishable(&result), "check-in merge failed: {:?}", result.outcome);
            store::install(directory, &merged)
        }.await;
        finish(directory, generation, check_in, None)?;
        let completed = inspect(directory)?;
        for (id, mut stream) in waiting {
            if let Some(r) = completed.receipts.get(&id) { let _ = answer(&mut stream, Ok(r.clone())).await; }
        }
        Ok::<(), anyhow::Error>(())
    }.await;
    if let Err(e) = operation {
        finish(directory, generation, Err(e), Some(&request.id))?;
    }
    let s = inspect(directory)?;
    s.receipts
        .get(&request.id)
        .cloned()
        .context("start receipt missing")
}

async fn signal(mut rx: watch::Receiver<bool>) {
    if rx.wait_for(|v| *v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn connect(path: &Path) -> Result<UnixStream> {
    let short = crate::socket::Short::of(path)?;
    Ok(UnixStream::connect(short.path()).await?)
}

async fn ready(path: &Path, check: &crate::workspace::Readiness) -> Result<()> {
    tokio::time::timeout(Duration::from_millis(check.timeout_ms), async {
        loop {
            let attempt = async {
                let mut s = connect(path).await?;
                let mut bytes = vec![0; check.prefix.len()];
                s.read_exact(&mut bytes).await?;
                ensure!(
                    bytes == check.prefix.as_bytes(),
                    "readiness protocol mismatch"
                );
                Ok::<_, anyhow::Error>(())
            };
            if tokio::time::timeout(Duration::from_secs(1), attempt)
                .await
                .is_ok_and(|r| r.is_ok())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("guest setup/readiness deadline exceeded")?;
    Ok(())
}

async fn receive<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(1), async {
        let mut line = Vec::new();
        BufReader::new(stream)
            .take(16385)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(
            line.len() <= 16384 && line.last() == Some(&b'\n'),
            "invalid control frame"
        );
        Ok(serde_json::from_slice(&line)?)
    })
    .await
    .context("control request timed out")?
}
async fn answer(
    stream: &mut UnixStream,
    response: std::result::Result<Receipt, String>,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(&response)?;
    bytes.push(b'\n');
    tokio::time::timeout(Duration::from_secs(1), stream.write_all(&bytes)).await??;
    Ok(())
}

/// Write a control reply off the main event loop so a slow reader cannot stall it.
fn send_answer(mut stream: UnixStream, response: std::result::Result<Receipt, String>) {
    tokio::spawn(async move {
        let _ = answer(&mut stream, response).await;
    });
}

/// Request clean stop. Before ready, the owner instead cancels setup and does
/// not check in. A lost response is recovered by replaying this exact request.
pub async fn stop(directory: &Path, request: &Request) -> Result<Receipt> {
    let s = inspect(directory)?;
    if let Some(r) = s.replay("stop", request)? {
        return Ok(r);
    }
    ensure!(
        matches!(s.phase, Phase::Starting | Phase::Ready),
        "workspace is not running"
    );
    let mut stream = connect(&directory.join("control.sock")).await?;
    let mut bytes = serde_json::to_vec(request)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    // A check-in can take the maintenance deadline, beyond the short request
    // parser bound. Limit the response independently.
    tokio::time::timeout(
        Duration::from_millis(s.profile.maintenance_ms + 30_000),
        async {
            let mut line = Vec::new();
            BufReader::new(&mut stream)
                .take(16385)
                .read_until(b'\n', &mut line)
                .await?;
            ensure!(
                line.len() <= 16384 && line.last() == Some(&b'\n'),
                "stop response lost; inspect/replay the request"
            );
            let response: std::result::Result<Receipt, String> = serde_json::from_slice(&line)?;
            response.map_err(anyhow::Error::msg)
        },
    )
    .await
    .context("stop response timed out; inspect/replay the request")?
}

/// Capture the checked-in project. The receipt identifies the immutable tree
/// under `captures/<request-id>/out/tree`. Running workspaces are refused.
pub async fn capture<B: Backend + Sync>(
    backend: &B,
    directory: &Path,
    request: &Request,
) -> Result<Receipt> {
    let _owner = Lock::acquire(directory, "owner.lock")?;
    let s = inspect(directory)?;
    check_backend(backend, &s.profile)?;
    if let Some(r) = s.replay("capture", request)? {
        return Ok(r);
    }
    ensure!(
        s.phase == Phase::Stopped && s.head.is_some(),
        "capture requires a stopped initialized workspace"
    );
    update(directory, s.generation, |s| {
        s.admit("capture", request);
        Ok(())
    })?;
    let dir = directory.join("captures").join(&request.id);
    let result = async {
        let mut spec = maintenance(&s.profile, s.head.as_ref());
        spec.tree = Some(Tree {
            input: None,
            output: true,
            at: Some(s.profile.project_path.clone()),
            exclude: s.profile.exclude.clone(),
        });
        let p = microvm::backend::prepare(backend, spec, &dir).await?;
        let r = p.run(std::future::pending()).await?;
        ensure!(
            r.outcome == Outcome::Exited && r.exit_code == Some(0) && r.tree_sha256.is_some(),
            "capture failed: {:?}{}",
            r.outcome,
            r.reason
                .as_deref()
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default()
        );
        microvm::tree::identify(&dir.join("out/tree")).map_err(Into::into)
    }
    .await;
    update(directory, s.generation, |s| {
        let (tree, error) = match result {
            Ok(t) => (Some(t), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        let mut receipt = s.finish(&request.id, error)?;
        receipt.tree = tree;
        s.receipts.insert(request.id.clone(), receipt.clone());
        Ok(receipt)
    })
}
