//! `room`: the environment service hosted by itself, the owner of one
//! workspace session, the ssh relay of a ready session, and the clone of a
//! public GitHub repository.
#![allow(clippy::print_stdout, clippy::print_stderr)] // a command line prints its results and errors
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use room::prepare::{AccessRuntime, Arg, Caller, Commands, Config, Request};
use room::service::{Host, HostFuture};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Persistent microVM workspaces from environment definitions.
#[derive(Parser)]
#[command(name = "room", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the environment service on its private socket until stopped
    Serve {
        /// The service configuration (registry, runtime_dir, runtime_config, optional global and catalog_url)
        #[arg(long)]
        config: PathBuf,
    },
    /// Own one session of a prepared copy in the foreground (started by the service)
    Own {
        directory: PathBuf,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        revision: u64,
    },
    /// Clone one or more public HTTPS Git repositories in a microVM into a new directory (room-clone/1 or room-clone/2) and print the record
    Clone {
        /// https://<host>/<owner>/<name> (optional when --repo is passed)
        url: Option<String>,
        /// The branch, tag or commit (single URL only); without it the default branch
        #[arg(long = "ref", value_name = "REF")]
        reference: Option<String>,
        /// Repository spec `<URL>[@<REF>][=<DIR>]`; may be given several times
        #[arg(long = "repo", value_name = "SPEC")]
        repos: Vec<String>,
        /// Extra public HTTPS egress host:port allowlist entry; may be given several times
        #[arg(long = "allow-host", value_name = "HOST:PORT")]
        allow_hosts: Vec<String>,
        /// The runtime configuration whose backend runs the clone (the service's runtime_config)
        #[arg(long)]
        runtime_config: PathBuf,
        /// The image cache, where the clone run's image is built once
        #[arg(long)]
        images: PathBuf,
        /// The new directory of the clone; it must not exist
        #[arg(long)]
        output: PathBuf,
    },
    /// Relay a ready generation's guest endpoint to standard input and output (an ssh ProxyCommand)
    Connect {
        directory: PathBuf,
        #[arg(long)]
        generation: u64,
        #[arg(long)]
        port: Option<u16>,
    },
}

/// room's own fields beside the runtime's: the pinned access runtime.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoomFields {
    /// A pinned `room-access/1` file.
    access: microvm::Artifact,
}

impl RoomFields {
    fn of(config: &Config) -> Result<RoomFields> {
        Ok(serde_json::from_value(serde_json::Value::Object(
            config.caller.clone(),
        ))?)
    }
}

/// Preparation with the access runtime only: no editor layer or lines.
struct Access(AccessRuntime);

impl Caller for Access {
    async fn check(&self) -> Result<()> {
        Ok(())
    }
    fn files(&self) -> &[&'static str] {
        &[]
    }
    fn guest_path(&self, _: &mut BTreeMap<String, String>) {}
    fn bootstrap(&self) -> Result<String> {
        Ok(String::new())
    }
    fn access_files(&self) -> Result<Vec<microvm::spec::GuestFile>> {
        Ok(self.0.files.clone())
    }
    async fn layers(&self, _: &Path) -> Result<Vec<microvm::Artifact>> {
        Ok(vec![])
    }
}

/// This program as the one that owns sessions and relays connections.
struct Room {
    executable: PathBuf,
}

impl Commands for Room {
    fn program(&self) -> &Path {
        &self.executable
    }
    fn prefix(&self, _: &Path, action: &'static str) -> Vec<Arg> {
        vec![Arg::Word(action)]
    }
}

impl Host for Room {
    fn check(&self, config: &Config) -> Result<()> {
        AccessRuntime::read(&RoomFields::of(config)?.access).map(|_| ())
    }
    fn prepare<'a>(
        &'a self,
        definition: room::definition::Resolved,
        project: &'a Path,
        origin: Option<&'a room::import::Origin>,
        config: Config,
        directory: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            let access = Access(AccessRuntime::read(&RoomFields::of(&config)?.access)?);
            room::prepare::prepare(definition, project, origin, config, &access, directory).await?;
            Ok(())
        })
    }
    fn prepare_with_origins<'a>(
        &'a self,
        definition: room::definition::Resolved,
        project: &'a Path,
        origin: Option<&'a room::import::Origin>,
        origins: &'a [room::import::Origin],
        config: Config,
        directory: &'a Path,
        with: &'a [String],
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            anyhow::ensure!(with.is_empty(), "this host adds nothing to a preparation");
            let access = Access(AccessRuntime::read(&RoomFields::of(&config)?.access)?);
            room::prepare::prepare_with_origins(
                definition, project, origin, origins, config, &access, directory,
            )
            .await?;
            Ok(())
        })
    }
    fn start<'a>(
        &'a self,
        directory: &'a Path,
        request: &'a Request,
        egress: Option<&'a microvm::spec::Egress>,
        owner: &'a microvm::spec::Owner,
    ) -> HostFuture<'a, microvm::workspace::Receipt> {
        Box::pin(async move {
            let session = room::prepare::Session {
                egress: egress.cloned(),
                owner: Some(owner.clone()),
                ..Default::default()
            };
            room::prepare::start(directory, request, self, &session).await
        })
    }
    fn open<'a>(&'a self, _: &'a Path) -> HostFuture<'a, ()> {
        Box::pin(async { bail!("room has no editor; connect with workspace.endpoint") })
    }
    fn connection(&self, directory: &Path) -> Result<room::prepare::Connection> {
        room::prepare::connection(directory, self)
    }
}

fn run(cli: Cli) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let executable = std::env::current_exe().context("own executable")?;
    match cli.command {
        Command::Serve { config } => {
            let config = room::service::Config::read(&config)?;
            let handle = runtime.handle().clone();
            // Drive the reactor while the blocking accept loop runs beside it.
            runtime.block_on(async move {
                tokio::task::spawn_blocking(move || {
                    room::service::serve(config, handle, Box::new(Room { executable }))
                })
                .await?
            })
        }
        Command::Own {
            directory,
            request_id,
            revision,
        } => {
            let request = Request {
                id: request_id,
                expected_revision: revision,
            };
            let receipt = runtime.block_on(room::prepare::own(&directory, &request, async {
                let _ = tokio::signal::ctrl_c().await;
            }))?;
            room::prepare::succeeded(&receipt)?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        Command::Clone {
            url,
            reference,
            repos,
            allow_hosts,
            runtime_config,
            images,
            output,
        } => {
            let mut specs = Vec::new();
            if let Some(url) = url {
                let repository = room::clone::Repository::parse(&url)?;
                if let Some(r) = reference.as_deref() {
                    room::clone::check_reference(r)?;
                }
                specs.push(room::clone::RepoSpec {
                    repository,
                    reference,
                    path: None,
                });
            } else if reference.is_some() {
                bail!("--ref applies only to a positional <URL>; use @<ref> in --repo");
            }
            for raw in &repos {
                specs.push(room::clone::parse_repo_spec(raw)?);
            }
            let request = room::clone::MultiRequest::new(specs, &allow_hosts)?;
            let config: Config =
                serde_json::from_value(room::rpc::read_private(&runtime_config, 1024 * 1024)?)?;
            let cloned = runtime.block_on(async {
                let backend = config.runtime.setup.backend(config.runtime.backend).await?;
                let mksquashfs = config.runtime.setup.mksquashfs_program();
                room::clone::clone_multi_with(&backend, &mksquashfs, &images, &request, &output)
                    .await
            })?;
            if cloned.is_single_root() {
                let raw = std::fs::read_to_string(cloned.directory.join(room::clone::RECORD))?;
                print!("{raw}");
            } else {
                println!("{}", serde_json::to_string_pretty(&cloned.record)?);
            }
            Ok(())
        }
        Command::Connect {
            directory,
            generation,
            port,
        } => runtime.block_on(room::prepare::connect(&directory, generation, port)),
    }
}

fn main() -> ExitCode {
    let cli: Cli = describe::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("room: {e:#}");
            ExitCode::FAILURE
        }
    }
}
