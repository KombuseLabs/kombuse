//! Root file systems for microVMs from recipes.
//!
//! A recipe is one Dockerfile, given as data: its caller decides which
//! recipes there are and reviews them. [`build`] checks it against the rules
//! that make an image the same when it is built again ([`check_recipe`]),
//! builds it with Docker with an empty context, so the Dockerfile is the
//! whole input, packs Docker's file system into a squashfs file, boots it
//! once with `sh -c true` on any [`Backend`], and only then keeps it.
//!
//! The cache keeps, per image:
//!
//! ```text
//! <id>.sqfs        the file system, owners and modes kept
//! <id>.json        ImageInfo: the file's SHA-256, what the export drops
//!                  (Env, WorkingDir, User), Docker's id
//! <id>.build.log   Docker's output
//! ```
//!
//! The JSON is written last, so an image without one is not built. A run on
//! a built image needs no Docker: [`ImageInfo::artifact`] is the pinned file
//! a spec names.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use microvm::backend::{Backend, Prepared, prepare};
use microvm::doctor::Check;
use microvm::result::Outcome;
use microvm::spec::{Machine, Root, Spec};
use microvm::{Artifact, hash};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// The format of an image's JSON in the cache.
pub const IMAGE_FORMAT: &str = "microvm-image/1";

/// `PATH` for a command when the image names none.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Why an image was not built, or not found.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The recipe breaks a rule, or cannot be read.
    #[error("recipe {name}: {why}")]
    Recipe {
        /// The recipe's name.
        name: String,
        /// The rule it breaks.
        why: String,
    },
    /// Docker, while the image was being made.
    #[error("docker {step}: {message}")]
    Docker {
        /// What Docker was asked to do.
        step: &'static str,
        /// Docker's words, or why it did not start.
        message: String,
    },
    /// `mksquashfs`, while the image was being packed.
    #[error("mksquashfs: {0}")]
    Pack(String),
    /// The new image did not run `sh -c true`, so it was not kept.
    #[error("the new image did not pass its probe run ({outcome}); see {}", run_dir.display())]
    Probe {
        /// How the probe run ended.
        outcome: String,
        /// Its run directory, kept.
        run_dir: PathBuf,
    },
    /// The cache, a file, or the probe run's backend.
    #[error(transparent)]
    Microvm(#[from] microvm::Error),
}

/// A result of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// One recipe: a Dockerfile and the name it goes by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipe {
    /// Its name: letters, digits, `-` and `_`.
    pub name: String,
    /// The Dockerfile.
    pub text: String,
}

impl Recipe {
    /// The recipe in the file `path`, named after it: `rust.Dockerfile` is
    /// `rust`.
    pub fn read(path: &Path) -> Result<Recipe> {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        let name = file.strip_suffix(".Dockerfile").unwrap_or(&file).to_owned();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Recipe {
                name,
                why: format!(
                    "{}: a recipe is named <name>.Dockerfile, with letters, digits, - and _",
                    path.display()
                ),
            });
        }
        let text = std::fs::read_to_string(path).map_err(|source| microvm::Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Recipe { name, text })
    }

    /// Its image id: the SHA-256 of `microvm-image/1`, its name and its
    /// text, as `sha256:<hex>`. The same recipe has the same id, and is
    /// built once.
    pub fn id(&self) -> String {
        let input = format!("{IMAGE_FORMAT}\0{}\0{}", self.name, self.text);
        format!("sha256:{}", hash::sha256_bytes(input.as_bytes()))
    }
}

/// The rules every recipe keeps, so that an image is the same when it is
/// built again:
///
/// - every `FROM` names its image by digest (`name@sha256:<64 hex>`), or an
///   earlier stage;
/// - a recipe that installs Debian packages reads them from
///   `snapshot.debian.org`, Debian as it was on one day, and never from
///   `deb.debian.org`;
/// - a recipe that downloads with `curl`, `wget` or `ADD` checks what it
///   got with `sha256sum`.
///
/// ```
/// let recipe = "FROM debian:bookworm-slim\nRUN true\n";
/// assert!(microvm::image::check_recipe(recipe).unwrap_err().contains("digest"));
/// ```
pub fn check_recipe(text: &str) -> Result<(), String> {
    let mut stages: Vec<String> = Vec::new();
    let mut saw_from = false;
    for line in logical_lines(text) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some(keyword) = words.first() else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("FROM") {
            let operands: Vec<&str> = words[1..]
                .iter()
                .copied()
                .filter(|word| !word.starts_with("--"))
                .collect();
            let image = operands.first().copied().unwrap_or_default();
            if !pinned(image) && !stages.iter().any(|stage| stage.eq_ignore_ascii_case(image)) {
                return Err(format!(
                    "`FROM {image}` names no digest; write name@sha256:<64 hex>, or an earlier stage"
                ));
            }
            if let [_, r#as, name] = operands.as_slice()
                && r#as.eq_ignore_ascii_case("AS")
            {
                stages.push((*name).to_owned());
            }
            saw_from = true;
        }
    }
    if !saw_from {
        return Err("the recipe has no FROM".to_owned());
    }
    let body = logical_lines(text)
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    let shell_command = |cmd: &str| {
        body.split(|c: char| {
            c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '`')
        })
        .map(|tok| tok.trim_matches(|c| matches!(c, '"' | '\'')))
        .any(|tok| tok == cmd || tok.rsplit('/').next() == Some(cmd))
    };
    let installs = body.contains("apt-get") || shell_command("apt");
    if installs {
        if !body.contains("snapshot.debian.org") {
            return Err("it installs Debian packages but not from snapshot.debian.org".to_owned());
        }
        if body.contains("deb.debian.org") {
            return Err("it reads deb.debian.org, which changes from day to day".to_owned());
        }
    }
    let downloads = shell_command("curl")
        || shell_command("wget")
        || body.lines().any(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|word| word == "add")
        });
    if downloads && !body.contains("sha256sum") && !body.contains("--checksum=sha256:") {
        return Err("it downloads without checking a SHA-256".to_owned());
    }
    Ok(())
}

/// The Dockerfile's instructions, with continued lines joined and comments
/// left out.
fn logical_lines(text: &str) -> impl Iterator<Item = String> + '_ {
    let mut lines = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'));
    std::iter::from_fn(move || {
        let mut joined = String::new();
        for line in lines.by_ref() {
            match line.trim_end().strip_suffix('\\') {
                Some(head) => {
                    joined.push_str(head);
                    joined.push(' ');
                }
                None => {
                    joined.push_str(line);
                    return Some(joined);
                }
            }
        }
        (!joined.is_empty()).then_some(joined)
    })
}

/// `name@sha256:<64 lower-case hex>`.
fn pinned(image: &str) -> bool {
    image
        .split_once("@sha256:")
        .is_some_and(|(name, digest)| !name.is_empty() && hash::is_sha256(digest))
}

/// A built image: what `<id>.json` in the cache holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageInfo {
    /// [`IMAGE_FORMAT`].
    pub format: String,
    /// The recipe it was made from.
    pub recipe: String,
    /// Its id ([`Recipe::id`]).
    pub id: String,
    /// The squashfs file's SHA-256, lower-case hex.
    pub sha256: String,
    /// The id Docker gave the image it built.
    pub docker_image: String,
    /// The image's environment, `NAME=value` each, which the export drops.
    pub env: Vec<String>,
    /// The image's working directory, if it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// The image's user, if it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

impl ImageInfo {
    /// The image's environment as a map, with `PATH` set to
    /// [`DEFAULT_PATH`] when the image names none.
    pub fn environment(&self) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> = self
            .env
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        env.entry("PATH".to_owned())
            .or_insert_with(|| DEFAULT_PATH.to_owned());
        env
    }

    /// The image file in `cache`, pinned, as a spec names it.
    pub fn artifact(&self, cache: &Path) -> Artifact {
        Artifact {
            path: paths(cache, &self.id).0,
            version: Some(format!("{} {}", self.recipe, self.id)),
            sha256: self.sha256.clone(),
        }
    }
}

/// The image file and its JSON for `id` in `cache`.
fn paths(cache: &Path, id: &str) -> (PathBuf, PathBuf) {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    (
        cache.join(format!("{hex}.sqfs")),
        cache.join(format!("{hex}.json")),
    )
}

/// The built image of `recipe` in `cache`, or `None` while it is not built.
pub fn built(recipe: &Recipe, cache: &Path) -> Result<Option<ImageInfo>> {
    by_id(&recipe.id(), cache)
}

/// The image with the id `id` in `cache`, or `None` when there is none, or
/// its file is missing.
pub fn by_id(id: &str, cache: &Path) -> Result<Option<ImageInfo>> {
    let (file, json) = paths(cache, id);
    let text = match std::fs::read(&json) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(microvm::Error::Io { path: json, source }.into()),
    };
    let info: ImageInfo = serde_json::from_slice(&text).map_err(|err| microvm::Error::Io {
        path: json.clone(),
        source: err.into(),
    })?;
    if info.format != IMAGE_FORMAT || info.id != id || !file.is_file() {
        return Ok(None);
    }
    Ok(Some(info))
}

/// What [`build`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Built {
    /// The image was in the cache already; nothing was built.
    AlreadyThere,
    /// The image was built, packed, probed and put into the cache.
    Now,
}

/// Builds the image of `recipe` into `cache`, unless it is there already,
/// and returns what its JSON says and whether it was built now. Needs
/// Docker and `mksquashfs`; the probe run boots it on `backend`. Docker
/// keeps its own copy, tagged `microvm-image:<first 16 hex digits of the
/// id>`. `mksquashfs` is the one of `PATH`.
pub async fn build<B: Backend + Sync>(
    recipe: &Recipe,
    cache: &Path,
    backend: &B,
) -> Result<(ImageInfo, Built)> {
    build_with(recipe, cache, backend, Path::new("mksquashfs")).await
}

/// [`build`], packing with the program `mksquashfs` (a setup's pinned
/// one, `microvm::backends::Setup::mksquashfs_program`).
pub async fn build_with<B: Backend + Sync>(
    recipe: &Recipe,
    cache: &Path,
    backend: &B,
    mksquashfs: &Path,
) -> Result<(ImageInfo, Built)> {
    check_recipe(&recipe.text).map_err(|why| Error::Recipe {
        name: recipe.name.clone(),
        why,
    })?;
    if let Some(info) = built(recipe, cache)? {
        return Ok((info, Built::AlreadyThere));
    }
    let id = recipe.id();
    let hex = id.trim_start_matches("sha256:").to_owned();
    let tag = format!("microvm-image:{}", &hex[..16]);
    std::fs::create_dir_all(cache).map_err(|source| microvm::Error::Io {
        path: cache.to_path_buf(),
        source,
    })?;
    let cache = std::path::absolute(cache).map_err(|source| microvm::Error::Io {
        path: cache.to_path_buf(),
        source,
    })?;
    let (file, json) = paths(&cache, &id);
    let log = cache.join(format!("{hex}.build.log"));

    docker_build(recipe, &tag, &log).await?;
    let (docker_image, config) = inspect(&tag).await?;
    let part = Part(cache.join(format!(".{hex}.sqfs.part-{}", std::process::id())));
    export(&tag, &part.0, mksquashfs).await?;
    let sha256 = hash::sha256_file(&part.0).map_err(|source| microvm::Error::Io {
        path: part.0.clone(),
        source,
    })?;
    let info = ImageInfo {
        format: IMAGE_FORMAT.to_owned(),
        recipe: recipe.name.clone(),
        id: id.clone(),
        sha256: sha256.clone(),
        docker_image,
        env: config.env.unwrap_or_default(),
        working_dir: config.working_dir.filter(|dir| !dir.is_empty()),
        user: config.user.filter(|user| !user.is_empty()),
    };
    let candidate = Artifact {
        path: part.0.clone(),
        version: None,
        sha256,
    };
    probe(&candidate, &info, &cache, &hex, backend).await?;

    part.keep(&file)?;
    let mut text = serde_json::to_vec_pretty(&info).map_err(|err| microvm::Error::Io {
        path: json.clone(),
        source: err.into(),
    })?;
    text.push(b'\n');
    let partial = json.with_extension("json.part");
    std::fs::write(&partial, &text)
        .and_then(|()| std::fs::rename(&partial, &json))
        .map_err(|source| microvm::Error::Io { path: json, source })?;
    Ok((info, Built::Now))
}

/// A file being made, removed when dropped unless kept.
struct Part(PathBuf);

impl Part {
    fn keep(self, target: &Path) -> Result<()> {
        std::fs::rename(&self.0, target).map_err(|source| microvm::Error::Io {
            path: target.to_path_buf(),
            source,
        })?;
        std::mem::forget(self);
        Ok(())
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `sh -c true` in a VM on the new image, before it is kept. Its run
/// directory is removed when it passed and kept when it did not.
async fn probe<B: Backend + Sync>(
    image: &Artifact,
    info: &ImageInfo,
    cache: &Path,
    hex: &str,
    backend: &B,
) -> Result<()> {
    let run_dir = cache.join(format!(".probe-{}-{}", &hex[..16], std::process::id()));
    let _ = std::fs::remove_dir_all(&run_dir);
    let mut spec = Spec::new(
        Machine {
            cpus: 1,
            memory_mib: 512,
        },
        Root::Image {
            image: image.clone(),
            layers: vec![],
            keep_upper: None,
        },
        vec!["sh".to_owned(), "-c".to_owned(), "true".to_owned()],
        "/",
        60_000,
    );
    spec.command.env = info.environment();
    let result = prepare(backend, spec, &run_dir)
        .await?
        .run(std::future::pending())
        .await?;
    if result.outcome == Outcome::Exited && result.exit_code == Some(0) {
        let _ = std::fs::remove_dir_all(&run_dir);
        return Ok(());
    }
    let name = serde_json::to_value(result.outcome)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    let outcome = match result.exit_code {
        Some(code) => format!("{name} {code}"),
        None => name,
    };
    Err(Error::Probe { outcome, run_dir })
}

/// `docker build` of the recipe, fed on standard input with no context;
/// Docker's output goes to `log`.
async fn docker_build(recipe: &Recipe, tag: &str, log: &Path) -> Result<()> {
    let io = |source| microvm::Error::Io {
        path: log.to_path_buf(),
        source,
    };
    let log_file = std::fs::File::create(log).map_err(io)?;
    let mut child = Command::new("docker")
        .args(["build", "--progress", "plain", "--tag", tag, "-"])
        .stdin(Stdio::piped())
        .stdout(log_file.try_clone().map_err(io)?)
        .stderr(log_file)
        .spawn()
        .map_err(|err| docker_missing("build", &err))?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt as _;
        stdin
            .write_all(recipe.text.as_bytes())
            .await
            .map_err(|err| Error::Docker {
                step: "build",
                message: err.to_string(),
            })?;
    }
    let status = child.wait().await.map_err(|err| Error::Docker {
        step: "build",
        message: err.to_string(),
    })?;
    if !status.success() {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        let tail: Vec<&str> = text.lines().rev().take(5).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err(Error::Docker {
            step: "build",
            message: format!("{status}; {}: {}", log.display(), tail.join(" | ")),
        });
    }
    Ok(())
}

/// The part of Docker's image configuration a run uses.
#[derive(Deserialize)]
struct Config {
    #[serde(rename = "Env")]
    env: Option<Vec<String>>,
    #[serde(rename = "WorkingDir")]
    working_dir: Option<String>,
    #[serde(rename = "User")]
    user: Option<String>,
}

/// Docker's id of the image tagged `tag`, and its configuration.
async fn inspect(tag: &str) -> Result<(String, Config)> {
    let output = docker(
        "inspect",
        &[
            "image",
            "inspect",
            "--format",
            "{{.Id}} {{json .Config}}",
            tag,
        ],
    )
    .await?;
    let (docker_id, config) = output.trim().split_once(' ').ok_or_else(|| Error::Docker {
        step: "inspect",
        message: format!("unexpected answer: {output}"),
    })?;
    let config: Config = serde_json::from_str(config).map_err(|err| Error::Docker {
        step: "inspect",
        message: err.to_string(),
    })?;
    Ok((docker_id.to_owned(), config))
}

/// The image's file system, through a container that never runs:
/// `docker export | mksquashfs - <out> -tar`, which takes owners and modes
/// from the tar headers and so needs no root.
async fn export(tag: &str, out: &Path, mksquashfs: &Path) -> Result<()> {
    let container = docker("create", &["create", tag]).await?.trim().to_owned();
    let packed = pack(&container, out, mksquashfs).await;
    let _ = docker("rm", &["rm", &container]).await;
    packed
}

async fn pack(container: &str, out: &Path, mksquashfs: &Path) -> Result<()> {
    let mut export = Command::new("docker")
        .args(["export", container])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| docker_missing("export", &err))?;
    let stream: Stdio = export
        .stdout
        .take()
        .ok_or_else(|| Error::Docker {
            step: "export",
            message: "no output".to_owned(),
        })?
        .try_into()
        .map_err(|err: std::io::Error| Error::Docker {
            step: "export",
            message: err.to_string(),
        })?;
    let squash = Command::new(mksquashfs)
        .arg("-")
        .arg(out)
        .args([
            "-tar",
            "-comp",
            "zstd",
            "-quiet",
            "-no-progress",
            "-noappend",
        ])
        .stdin(stream)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    let (exported, squashed) = tokio::join!(export.wait_with_output(), squash);
    let squashed = squashed.map_err(|err| Error::Pack(format!("cannot run it: {err}")))?;
    let exported = exported.map_err(|err| Error::Docker {
        step: "export",
        message: err.to_string(),
    })?;
    if !exported.status.success() {
        return Err(Error::Docker {
            step: "export",
            message: String::from_utf8_lossy(&exported.stderr).trim().to_owned(),
        });
    }
    if !squashed.status.success() {
        return Err(Error::Pack(
            String::from_utf8_lossy(&squashed.stderr).trim().to_owned(),
        ));
    }
    Ok(())
}

/// `docker <args>`'s standard output, or what went wrong.
async fn docker(step: &'static str, args: &[&str]) -> Result<String> {
    let output = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|err| docker_missing(step, &err))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(Error::Docker {
            step,
            message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

fn docker_missing(step: &'static str, err: &std::io::Error) -> Error {
    let message = if err.kind() == std::io::ErrorKind::NotFound {
        "Docker is not installed or not on PATH; only building an image needs it".to_owned()
    } else {
        format!("cannot run docker: {err}")
    };
    Error::Docker { step, message }
}

/// Docker, which builds images; a run on a built image does without.
pub fn docker_check() -> Check {
    let need = "Docker, for building images only";
    let output = std::process::Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output();
    match output {
        Ok(output) if output.status.success() => Check::met(
            need,
            format!("Docker {}", String::from_utf8_lossy(&output.stdout).trim()),
        ),
        Ok(output) => Check::unmet(
            need,
            format!(
                "the Docker daemon does not answer: {}",
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
            ),
        )
        .optional(),
        Err(_) => Check::unmet(need, "docker not found: install Docker to build images").optional(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_from_without_a_digest_is_refused() {
        let digest = "a".repeat(64);
        assert!(check_recipe(&format!("FROM rust:1@sha256:{digest}\nRUN true\n")).is_ok());
        assert!(check_recipe("FROM rust:1-slim-bookworm\n").is_err());
        assert!(
            check_recipe(&format!(
                "FROM --platform=linux/amd64 rust@sha256:{digest}\n"
            ))
            .is_ok()
        );
        assert!(check_recipe(&format!("FROM rust@sha256:{}\n", "A".repeat(64))).is_err());
        assert!(check_recipe(&format!("FROM rust@sha256:{digest} AS base\nFROM base\n")).is_ok());
        assert!(check_recipe(&format!("FROM rust@sha256:{digest} AS base\nFROM other\n")).is_err());
        assert!(check_recipe("RUN true\n").is_err());
    }

    #[test]
    fn packages_come_from_a_dated_snapshot_and_downloads_are_checked() {
        let from = format!("FROM debian@sha256:{}\n", "b".repeat(64));
        let apt = "RUN apt-get update && apt-get install -y git\n";
        assert!(check_recipe(&format!("{from}{apt}")).is_err());
        let snapshot = "RUN echo 'deb http://snapshot.debian.org/archive/debian/20261112T000000Z bookworm main' > /etc/apt/sources.list\n";
        assert!(check_recipe(&format!("{from}{snapshot}{apt}")).is_ok());
        assert!(
            check_recipe(&format!("{from}RUN curl -fsSLo /x https://example.com/x\n")).is_err()
        );
        assert!(
            check_recipe(&format!(
                "{from}RUN curl -fsSLo /x https://example.com/x \\\n && echo 'abc  /x' | sha256sum -c -\n"
            ))
            .is_ok()
        );
        // Tab-separated and path-qualified downloads and empty FROM stages are refused.
        assert!(
            check_recipe(&format!(
                "{from}RUN\tcurl\t-fsSLo /x https://example.com/x\n"
            ))
            .is_err()
        );
        assert!(
            check_recipe(&format!("{from}RUN /usr/bin/wget\thttps://example.com/x\n")).is_err()
        );
        assert!(check_recipe(&format!("{from}ADD\thttps://example.com/x /x\n")).is_err());
        assert!(
            check_recipe(&format!(
                "{from}ADD\t--checksum=sha256:{} https://example.com/x /x\n",
                "c".repeat(64)
            ))
            .is_ok()
        );
        assert!(check_recipe(&format!("{from}FROM\n")).is_err());
        // Substring matches inside package names do not falsely trigger the rule.
        assert!(check_recipe(&format!("{from}RUN echo libcurl-dev\n")).is_ok());
    }

    #[test]
    fn the_id_follows_the_name_and_the_text() {
        let a = Recipe {
            name: "a".into(),
            text: "FROM x\n".into(),
        };
        let b = Recipe {
            text: "FROM y\n".into(),
            ..a.clone()
        };
        let c = Recipe {
            name: "c".into(),
            ..a.clone()
        };
        assert_eq!(a.id(), a.clone().id());
        assert_ne!(a.id(), b.id());
        assert_ne!(a.id(), c.id());
        assert!(a.id().starts_with("sha256:"));
    }

    #[test]
    fn the_images_environment_keeps_its_path_or_gets_one() {
        let mut info = ImageInfo {
            format: IMAGE_FORMAT.to_owned(),
            recipe: "rust".to_owned(),
            id: "sha256:1".to_owned(),
            sha256: "2".repeat(64),
            docker_image: "sha256:3".to_owned(),
            env: vec![
                "PATH=/usr/local/cargo/bin:/usr/bin".to_owned(),
                "CARGO_HOME=/usr/local/cargo".to_owned(),
            ],
            working_dir: None,
            user: None,
        };
        let env = info.environment();
        assert_eq!(env["PATH"], "/usr/local/cargo/bin:/usr/bin");
        assert_eq!(env["CARGO_HOME"], "/usr/local/cargo");
        info.env.clear();
        assert_eq!(info.environment()["PATH"], DEFAULT_PATH);
    }
}
