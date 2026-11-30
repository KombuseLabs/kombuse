//! Persistent workspace commands; runtime construction stays at the CLI edge.
use anyhow::{Context as _, Result, ensure};
use clap::{Args, Subcommand};
use microvm::workspace::{Creation, Receipt, Request};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Subcommand)]
pub enum Command {
    /// Import a frozen project and profile from a creation JSON file
    Create {
        input: PathBuf,
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        request_id: String,
    },
    /// Start a detached owner and wait for verified guest readiness
    Start(Target),
    /// Stop cleanly and wait for durable check-in; pre-ready stop cancels setup
    Stop(Target),
    /// Read the authoritative snapshot without changing anything
    Inspect { directory: PathBuf },
    /// Recover an abandoned owner without advancing the head
    Reconcile(Target),
    /// Export the checked-in project; refuses running workspaces
    Capture(Target),
    /// Tombstone a stopped workspace and retain request replay history
    Delete(Target),
    /// Own a session in the foreground (normally started by workspace start)
    #[command(hide = true)]
    Own(Target),
}
#[derive(Args)]
pub struct Target {
    directory: PathBuf,
    #[arg(long)]
    request_id: String,
    #[arg(long)]
    revision: u64,
}
impl Target {
    fn request(&self) -> Request {
        Request {
            id: self.request_id.clone(),
            expected_revision: self.revision,
        }
    }
}

pub fn run(command: Command) -> Result<serde_json::Value> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let receipt = match command {
            Command::Inspect { directory } => {
                return Ok(serde_json::to_value(microvm::workspace::inspect(
                    &std::path::absolute(directory)?,
                )?)?);
            }
            Command::Create {
                input,
                directory,
                request_id,
            } => {
                let input: Creation = serde_json::from_slice(&std::fs::read(input)?)?;
                let runtime = input
                    .profile
                    .runtime
                    .as_ref()
                    .context("profile.runtime is required by the CLI")?;
                let backend = runtime.setup.backend(runtime.backend).await?;
                microvm::workspace::create(
                    &backend,
                    &std::path::absolute(directory)?,
                    input,
                    &Request {
                        id: request_id,
                        expected_revision: 0,
                    },
                    cancel(),
                )
                .await?
            }
            Command::Start(target) => start(target).await?,
            Command::Own(target) => {
                let dir = std::path::absolute(&target.directory)?;
                let state = microvm::workspace::inspect(&dir)?;
                let runtime = state
                    .profile
                    .runtime
                    .context("profile.runtime is required by the CLI")?;
                let backend = runtime.setup.backend(runtime.backend).await?;
                microvm::workspace::own(&backend, &dir, &target.request(), cancel()).await?
            }
            Command::Stop(target) => {
                microvm::workspace::stop(
                    &std::path::absolute(&target.directory)?,
                    &target.request(),
                )
                .await?
            }
            Command::Reconcile(target) => microvm::workspace::reconcile(
                &std::path::absolute(&target.directory)?,
                &target.request(),
            )?,
            Command::Delete(target) => microvm::workspace::delete(
                &std::path::absolute(&target.directory)?,
                &target.request(),
            )?,
            Command::Capture(target) => {
                let dir = std::path::absolute(&target.directory)?;
                let state = microvm::workspace::inspect(&dir)?;
                let runtime = state
                    .profile
                    .runtime
                    .context("profile.runtime is required by the CLI")?;
                let backend = runtime.setup.backend(runtime.backend).await?;
                microvm::workspace::capture(&backend, &dir, &target.request()).await?
            }
        };
        ensure!(
            receipt.error.is_none(),
            "{} failed: {} (receipt {} at revision {})",
            receipt.action,
            receipt.error.as_deref().unwrap_or_default(),
            receipt.request.id,
            receipt.revision
        );
        Ok(serde_json::to_value(receipt)?)
    })
}
async fn cancel() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn replay(dir: &Path, request: &Request) -> Result<Option<Receipt>> {
    let s = microvm::workspace::inspect(dir)?;
    if let Some(r) = s.receipts.get(&request.id) {
        ensure!(
            r.action == "start" && r.request == *request,
            "request id reused with different input"
        );
        return Ok(Some(r.clone()));
    }
    Ok(None)
}
async fn start(target: Target) -> Result<Receipt> {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};
    let directory = std::path::absolute(&target.directory)?;
    let request = target.request();
    if let Some(r) = replay(&directory, &request)? {
        return Ok(r);
    }
    let s = microvm::workspace::inspect(&directory)?;
    let pending = s.pending.get(&request.id);
    if let Some(p) = pending {
        ensure!(
            p.action == "start" && p.request == request,
            "pending request id reused with different input"
        );
    } else {
        ensure!(
            s.revision == request.expected_revision
                && s.phase == microvm::workspace::Phase::Stopped,
            "workspace revision/phase changed"
        );
    }
    // Spawn only if this request was not already admitted. An abandoned pending
    // request requires reconcile, never a second owner claiming its generation.
    let mut child = if pending.is_none() {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(directory.join("owner.log"))?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["workspace", "own"])
            .arg(&directory)
            .arg("--request-id")
            .arg(&request.id)
            .arg("--revision")
            .arg(request.expected_revision.to_string());
        command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // This child owns only its new VM. It is detached from the launching
        // terminal, not from the workspace owner lock or control protocol.
        unsafe {
            command.pre_exec(|| {
                if libc_setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        Some(command.spawn()?)
    } else {
        None
    };
    let deadline = tokio::time::Instant::now()
        + Duration::from_millis(s.profile.readiness.timeout_ms + 60_000);
    loop {
        if let Some(r) = replay(&directory, &request)? {
            return Ok(r);
        }
        if let Some(child) = &mut child
            && let Some(status) = child.try_wait()?
        {
            // The final publication may have happened between the two reads.
            if let Some(r) = replay(&directory, &request)? {
                return Ok(r);
            }
            anyhow::bail!("owner exited ({status}); inspect owner.log and reconcile the workspace");
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "start outcome unknown; inspect/replay or reconcile the workspace"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
// setsid is used only in the forked child's pre_exec callback.
unsafe extern "C" {
    fn setsid() -> i32;
}
fn libc_setsid() -> i32 {
    unsafe { setsid() }
}
