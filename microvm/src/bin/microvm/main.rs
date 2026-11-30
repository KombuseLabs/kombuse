//! `microvm`: the command line of microvm.
//!
//! - `microvm build init --out DIR` builds the guest init (`microvm-init`)
//!   and the test program `probe` for the guest's musl target
//!   (`--arch x86_64|aarch64`, by default this machine's), statically, into
//!   the new directory DIR, checks that neither needs a loader, and prints
//!   `build.json`, which it also writes there: each file pinned by path and
//!   SHA-256. It builds on Linux and on macOS.
//! - `microvm build e2fsprogs --source e2fsprogs-1.47.4.tar.xz --out DIR`
//!   builds `mke2fs`, `e2fsck`, `debugfs` and `resize2fs` from the pinned
//!   source with this machine's C compiler (Linux or macOS) and prints them
//!   pinned, with the setup's `e2fsprogs` section that names them.
//! - `microvm build initramfs --init FILE --out FILE` packs the init as
//!   `/init` into a `newc` archive and prints the archive pinned.
//! - `microvm build kernel --source linux-6.1.155.tar.xz --out DIR` builds
//!   the libkrun guest kernel from the pinned source and microvm's
//!   configuration fragment for the guest's architecture (`--arch`), checks
//!   every option it sets, and prints it pinned: `vmlinux` for x86_64, the
//!   raw `Image` for aarch64. The kernel's own build runs on Linux only.
//! - `microvm fetch` downloads the pinned Firecracker and guest kernel into
//!   the cache and checks each; a file that does not match is not kept.
//! - `microvm doctor [--backend firecracker|libkrun]` says what a run on
//!   that backend (Firecracker without `--backend`) needs on this machine,
//!   whether each need is met, and what fixes it; `--setup` takes the
//!   backend's files, e2fsprogs and fence from a setup file (for libkrun
//!   the default setup file is read when there is one), and `--json`
//!   prints the report (`microvm-doctor/1`) with the one `reason` a user
//!   interface shows.
//!
//! - `microvm image build RECIPE --initramfs FILE --initramfs-sha256 HEX`
//!   builds a Dockerfile into a pinned squashfs image with Docker, boots it
//!   once on Firecracker, and prints what was kept; `microvm image show
//!   RECIPE` prints its id and whether it is built.
//!
//! Images are kept in `--images`, else `$XDG_CACHE_HOME/microvm/images` or
//! `~/.cache/microvm/images`. The cache is `--cache`, else `$XDG_CACHE_HOME/microvm/firecracker`, else
//! `~/.cache/microvm/firecracker`.
//!
//! Exit status 0 when the output was made (`doctor`: every need that is not
//! optional is met), 1 when it was not (nothing is left behind), 2 for a
//! command line it does not take.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command line prints its results and its errors"
)]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

mod build;
mod workspace;

use microvm::Artifact;
use microvm::firecracker::{DOWNLOADS, doctor};

/// Runs one command in a fresh microVM. So far: builds what a backend boots.
#[derive(Parser)]
#[command(name = "microvm", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Builds what a backend boots, from pinned sources
    #[command(subcommand)]
    Build(Build),
    /// Downloads the pinned Firecracker and guest kernel into the cache and checks each against its SHA-256; a file that does not match is not kept
    Fetch {
        /// The cache; without it, $XDG_CACHE_HOME/microvm/firecracker or ~/.cache/microvm/firecracker
        #[arg(long)]
        cache: Option<PathBuf>,
    },
    /// Runs a spec (microvm-spec/1) on the backend it is told; prints the result and exits with the command's status, 125 when it has none
    Run {
        /// The backend: firecracker or libkrun; nothing else is chosen and nothing falls back
        #[arg(long)]
        backend: microvm::backend::BackendId,
        /// The spec, a microvm-spec/1 file
        spec: PathBuf,
        /// The setup file (microvm-setup/1); without it, $XDG_CONFIG_HOME/microvm/setup.json or ~/.config/microvm/setup.json
        #[arg(long)]
        setup: Option<PathBuf>,
        /// The run directory, which must not exist or be empty; without it, a new one under $XDG_CACHE_HOME/microvm/runs
        #[arg(long)]
        run_dir: Option<PathBuf>,
    },
    /// Create and operate persistent workspaces
    #[command(subcommand)]
    Workspace(workspace::Command),
    /// Merge immutable workspace state layers inside a guest
    #[command(subcommand)]
    Layer(Layer),
    /// Root file systems from recipes (Dockerfiles)
    #[command(subcommand)]
    Image(Image),
    /// Says what a run on a backend needs on this machine, whether each need is met, and what fixes it; exits with 1 while one is not
    Doctor {
        /// The backend: firecracker (without it) or libkrun
        #[arg(long, default_value = "firecracker")]
        backend: microvm::backend::BackendId,
        /// The setup file (microvm-setup/1) to take the backend's files, e2fsprogs, mksquashfs and fence from; for libkrun without it, the default setup file when there is one
        #[arg(long, conflicts_with_all = ["cache", "initramfs"])]
        setup: Option<PathBuf>,
        /// Prints the report as JSON (microvm-doctor/1), with the one reason a user interface shows
        #[arg(long)]
        json: bool,
        /// The cache; without it, $XDG_CACHE_HOME/microvm/firecracker or ~/.cache/microvm/firecracker
        #[arg(long)]
        cache: Option<PathBuf>,
        /// The initramfs `microvm build initramfs` made
        #[arg(long, requires = "initramfs_sha256")]
        initramfs: Option<PathBuf>,
        /// Its SHA-256, as `microvm build initramfs` printed it
        #[arg(long, requires = "initramfs")]
        initramfs_sha256: Option<String>,
    },
}

#[derive(Subcommand)]
enum Layer {
    /// Merge lower and upper ext4 states relative to the pinned image/profile base
    Merge {
        lower: PathBuf,
        upper: PathBuf,
        /// Output ext4 state; must not exist
        #[arg(short, long)]
        out: PathBuf,
        /// JSON artifact descriptor of the base image (path and SHA-256)
        #[arg(long)]
        image: PathBuf,
        /// JSON artifact descriptors of profile layers, bottom first
        #[arg(long)]
        profile_layer: Vec<PathBuf>,
        #[arg(long)]
        backend: microvm::backend::BackendId,
        #[arg(long)]
        setup: Option<PathBuf>,
        #[arg(long)]
        run_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 120_000)]
        timeout_ms: u64,
    },
}

#[derive(Subcommand)]
enum Image {
    /// Builds the recipe with Docker, packs it, boots it once with `sh -c true` on Firecracker, and prints it pinned; an image built before is not built again
    Build {
        /// The recipe, a file named <name>.Dockerfile
        recipe: PathBuf,
        /// Where images are kept; without it, $XDG_CACHE_HOME/microvm/images or ~/.cache/microvm/images
        #[arg(long)]
        images: Option<PathBuf>,
        /// The cache of `microvm fetch`; without it, $XDG_CACHE_HOME/microvm/firecracker or ~/.cache/microvm/firecracker
        #[arg(long)]
        cache: Option<PathBuf>,
        /// The initramfs `microvm build initramfs` made, for the probe run
        #[arg(long)]
        initramfs: PathBuf,
        /// Its SHA-256, as `microvm build initramfs` printed it
        #[arg(long)]
        initramfs_sha256: String,
    },
    /// Prints the recipe's image id, and the image pinned when it is built
    Show {
        /// The recipe, a file named <name>.Dockerfile
        recipe: PathBuf,
        /// Where images are kept; without it, $XDG_CACHE_HOME/microvm/images or ~/.cache/microvm/images
        #[arg(long)]
        images: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum Build {
    /// Builds the guest init and the test program `probe`, statically for
    /// the guest's musl target, into a new directory, and prints build.json
    Init {
        /// The directory to make; must not exist
        #[arg(long)]
        out: PathBuf,
        /// The guest's architecture: x86_64 or aarch64; without it, this machine's
        #[arg(long)]
        arch: Option<build::Arch>,
        /// The microvm workspace to build from; without it, the one this
        /// program was built from
        #[arg(long)]
        source: Option<PathBuf>,
    },
    /// Builds the libkrun guest kernel from the pinned Linux 6.1.155 source archive into a new directory, and prints build.json
    Kernel {
        /// linux-6.1.155.tar.xz from kernel.org; checked against its SHA-256
        #[arg(long)]
        source: PathBuf,
        /// The directory to make; must not exist
        #[arg(long)]
        out: PathBuf,
        /// A prefix whose usr/bin holds flex, bison and m4, when the machine has none
        #[arg(long)]
        tools: Option<PathBuf>,
        /// Parallel jobs of make
        #[arg(long, default_value_t = 8)]
        jobs: usize,
        /// The guest's architecture: x86_64 or aarch64; without it, this machine's
        #[arg(long)]
        arch: Option<build::Arch>,
    },
    /// Builds mke2fs, e2fsck, debugfs and resize2fs from the pinned e2fsprogs 1.47.4 source into a new directory, and prints build.json with the setup's e2fsprogs section
    E2fsprogs {
        /// e2fsprogs-1.47.4.tar.xz from kernel.org; checked against its SHA-256
        #[arg(long)]
        source: PathBuf,
        /// The directory to make; must not exist
        #[arg(long)]
        out: PathBuf,
        /// Parallel jobs of make
        #[arg(long, default_value_t = 8)]
        jobs: usize,
    },
    /// Packs an init as /init into a newc initramfs and prints it pinned
    Initramfs {
        /// The init, a static program
        #[arg(long)]
        init: PathBuf,
        /// The archive to write; must not exist
        #[arg(long)]
        out: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli: Cli = describe::parse();
    let done = match cli.command {
        Command::Build(Build::Init { out, source, arch }) => {
            let source = source.unwrap_or_else(build::own_source);
            arch.map_or_else(build::host_arch, Ok)
                .and_then(|arch| build::init(&source, &out, arch))
        }
        Command::Build(Build::Initramfs { init, out }) => build::initramfs(&init, &out),
        Command::Build(Build::E2fsprogs { source, out, jobs }) => {
            build::e2fsprogs(&source, &out, jobs)
        }
        Command::Build(Build::Kernel {
            source,
            out,
            tools,
            jobs,
            arch,
        }) => arch
            .map_or_else(build::host_arch, Ok)
            .and_then(|arch| build::kernel(&source, &out, tools.as_deref(), jobs, arch)),
        Command::Fetch { cache } => fetch(&cache.unwrap_or_else(default_cache)),
        Command::Run {
            backend,
            spec,
            setup,
            run_dir,
        } => {
            return match run(backend, &spec, setup, run_dir) {
                Ok(result) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&result).unwrap_or_default()
                    );
                    let status = match (result.outcome, result.exit_code) {
                        (microvm::result::Outcome::Exited, Some(code)) => code,
                        _ => 125,
                    };
                    ExitCode::from(u8::try_from(status).unwrap_or(125))
                }
                Err(err) => {
                    eprintln!("microvm: {err:#}");
                    ExitCode::from(125)
                }
            };
        }
        Command::Workspace(command) => workspace::run(command),
        Command::Layer(Layer::Merge {
            lower,
            upper,
            out,
            image,
            profile_layer,
            backend,
            setup,
            run_dir,
            timeout_ms,
        }) => (|| {
            let image: Artifact = serde_json::from_slice(&std::fs::read(image)?)?;
            let mut layers = profile_layer
                .into_iter()
                .map(|path| Ok(serde_json::from_slice::<Artifact>(&std::fs::read(path)?)?))
                .collect::<anyhow::Result<Vec<_>>>()?;
            for path in [lower, upper] {
                let path = std::path::absolute(path)?;
                layers.push(Artifact {
                    sha256: microvm::hash::sha256_file(&path)?,
                    path,
                    version: None,
                });
            }
            let spec = microvm::Spec::merge(
                microvm::spec::Machine {
                    cpus: 1,
                    memory_mib: 256,
                },
                microvm::spec::Root::Image {
                    image,
                    layers,
                    keep_upper: Some(std::path::absolute(out)?),
                },
                timeout_ms,
            );
            let result = run_spec(backend, spec, setup, run_dir)?;
            anyhow::ensure!(
                result.kept_upper == Some(true),
                "merge did not produce a state: {:?}",
                result.outcome
            );
            Ok(serde_json::to_value(result)?)
        })(),
        Command::Image(Image::Show { recipe, images }) => (|| {
            let recipe = microvm::image::Recipe::read(&recipe)?;
            let images = images.unwrap_or_else(|| cache_home().join("images"));
            let built = microvm::image::built(&recipe, &images)?;
            Ok(serde_json::json!({
                "recipe": recipe.name,
                "id": recipe.id(),
                "rules": microvm::image::check_recipe(&recipe.text).err().unwrap_or_else(|| "kept".into()),
                "image": built.map(|info| info.artifact(&images)),
            }))
        })(),
        Command::Image(Image::Build {
            recipe,
            images,
            cache,
            initramfs,
            initramfs_sha256,
        }) => image_build(
            &recipe,
            &images.unwrap_or_else(|| cache_home().join("images")),
            &cache.unwrap_or_else(default_cache),
            Artifact {
                path: std::path::absolute(&initramfs).unwrap_or(initramfs),
                version: None,
                sha256: initramfs_sha256,
            },
        ),
        Command::Doctor {
            backend,
            setup,
            json,
            cache,
            initramfs,
            initramfs_sha256,
        } => {
            let pin = initramfs
                .zip(initramfs_sha256)
                .map(|(path, sha256)| Artifact {
                    path: std::path::absolute(&path).unwrap_or(path),
                    version: None,
                    sha256,
                });
            let mut checks = doctor_checks(backend, setup, cache, pin);
            checks.push(microvm::image::docker_check());
            let report = microvm::doctor::Report::new(backend, checks);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                for check in &report.checks {
                    println!(
                        "{:<8} {}: {}",
                        match (check.met, check.optional) {
                            (true, _) => "ok",
                            (false, false) => "missing",
                            (false, true) => "optional",
                        },
                        check.need,
                        check.detail
                    );
                }
            }
            return if report.ready {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
    };
    match done.and_then(|json| Ok(serde_json::to_string_pretty(&json)?)) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("microvm: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// `$XDG_CACHE_HOME/microvm`, else `~/.cache/microvm`.
fn cache_home() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(|| PathBuf::from(".cache"));
    base.join("microvm")
}

/// `doctor`'s checks for `backend`: from the setup file when one is named
/// (for libkrun also the default one, when it is there), else from the
/// command line's cache and initramfs (Firecracker) or nothing set up.
fn doctor_checks(
    backend: microvm::backend::BackendId,
    setup: Option<PathBuf>,
    cache: Option<PathBuf>,
    initramfs: Option<Artifact>,
) -> Vec<microvm::doctor::Check> {
    use microvm::backend::BackendId;
    use microvm::doctor::Check;
    let named = setup.is_some();
    let path = setup.or_else(|| {
        let path = default_setup();
        (backend == BackendId::Libkrun && path.exists()).then_some(path)
    });
    let (setup, unreadable) = match &path {
        Some(path) => match std::fs::read(path)
            .map_err(|err| err.to_string())
            .and_then(|bytes| {
                microvm::backends::Setup::from_json(&bytes).map_err(|err| err.to_string())
            }) {
            Ok(setup) => (Some(setup), None),
            Err(err) => (
                None,
                Some(Check::unmet(
                    "the setup file",
                    format!("{}: {err}", path.display()),
                )),
            ),
        },
        None => (None, None),
    };
    let e2fsprogs = setup.as_ref().and_then(|s| s.e2fsprogs.as_ref());
    let mksquashfs = setup.as_ref().and_then(|s| s.mksquashfs.as_ref());
    let mut checks = Vec::new();
    match backend {
        BackendId::Libkrun => {
            let k = setup.as_ref().and_then(|s| s.libkrun.as_ref());
            if k.is_none() && unreadable.is_none() {
                checks.push(Check::unmet(
                    "the setup's libkrun section",
                    match &path {
                        Some(path) => format!("{} has none", path.display()),
                        None => format!(
                            "no setup file: write one at {} (microvm-setup/1) or name it with --setup",
                            default_setup().display()
                        ),
                    },
                ));
            }
            checks.extend(unreadable);
            checks.extend(microvm::libkrun::doctor::check(
                &microvm::libkrun::doctor::Parts {
                    library: k.map(|k| &k.library),
                    kernel: k.map(|k| &k.kernel),
                    initramfs: k.map(|k| &k.initramfs),
                    worker: k.map(|k| &k.worker),
                    e2fsprogs,
                    mksquashfs,
                    fence: k.and_then(|k| k.fence.as_deref()),
                },
            ));
        }
        _ => {
            checks.extend(unreadable);
            let f = setup.as_ref().and_then(|s| s.firecracker.as_ref());
            if named && f.is_none() && setup.is_some() {
                checks.push(Check::unmet(
                    "the setup's firecracker section",
                    "the setup has none".to_owned(),
                ));
            }
            let cache = f
                .map(|f| f.cache.clone())
                .or(cache)
                .unwrap_or_else(default_cache);
            let initramfs = f.map(|f| f.initramfs.clone()).or(initramfs);
            checks.extend(doctor::check_with(
                &cache,
                initramfs.as_ref(),
                e2fsprogs,
                mksquashfs,
                f.and_then(|f| f.fence.as_deref()),
            ));
        }
    }
    checks
}

/// `$XDG_CONFIG_HOME/microvm/setup.json`, else `~/.config/microvm/setup.json`.
fn default_setup() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("microvm")
        .join("setup.json")
}

/// `run`: the spec on the backend `id`, cancelled by Ctrl-C.
fn run(
    id: microvm::backend::BackendId,
    spec: &std::path::Path,
    setup: Option<PathBuf>,
    run_dir: Option<PathBuf>,
) -> anyhow::Result<microvm::RunResult> {
    use anyhow::Context as _;
    let spec: microvm::Spec =
        serde_json::from_slice(&std::fs::read(spec).with_context(|| spec.display().to_string())?)
            .with_context(|| spec.display().to_string())?;
    run_spec(id, spec, setup, run_dir)
}

fn run_spec(
    id: microvm::backend::BackendId,
    spec: microvm::Spec,
    setup: Option<PathBuf>,
    run_dir: Option<PathBuf>,
) -> anyhow::Result<microvm::RunResult> {
    use anyhow::Context as _;
    use microvm::backend::Prepared as _;
    let setup_path = setup.unwrap_or_else(default_setup);
    let setup = microvm::backends::Setup::from_json(
        &std::fs::read(&setup_path).with_context(|| setup_path.display().to_string())?,
    )
    .with_context(|| setup_path.display().to_string())?;
    let run_dir = run_dir
        .unwrap_or_else(|| microvm::RunDir::new_name(&cache_home().join("runs"), Some(id.name())));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let backend = setup.backend(id).await?;
        let prepared = microvm::backend::prepare(&backend, spec, &run_dir).await?;
        // A signal handler that cannot be set up cancels nothing.
        let cancel = async {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        Ok(prepared.run(cancel).await?)
    })
}

/// The Firecracker cache: [`cache_home`]`/firecracker`.
fn default_cache() -> PathBuf {
    cache_home().join("firecracker")
}

/// `image build`: the recipe built into `images`, probed on Firecracker.
fn image_build(
    recipe: &std::path::Path,
    images: &std::path::Path,
    cache: &std::path::Path,
    initramfs: Artifact,
) -> anyhow::Result<serde_json::Value> {
    let recipe = microvm::image::Recipe::read(recipe)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let launch = microvm::firecracker::Launch::from_cache(cache, initramfs).await?;
        let backend = microvm::firecracker::Firecracker::new(launch);
        let (info, built) = microvm::image::build(&recipe, images, &backend).await?;
        Ok(serde_json::json!({
            "recipe": info.recipe,
            "id": info.id,
            "built": format!("{built:?}"),
            "image": info.artifact(images),
            "env": info.environment(),
            "working_dir": info.working_dir,
            "user": info.user,
        }))
    })
}

/// `fetch`: every pinned download into `cache`; what was done for each.
fn fetch(cache: &std::path::Path) -> anyhow::Result<serde_json::Value> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut done = serde_json::Map::new();
    for download in DOWNLOADS {
        let fetched = runtime.block_on(microvm::firecracker::fetch(&download, cache))?;
        done.insert(
            download.file.into(),
            serde_json::json!({
                "name": download.name,
                "path": cache.join(download.file),
                "sha256": download.sha256,
                "fetched": format!("{fetched:?}"),
            }),
        );
    }
    Ok(done.into())
}
