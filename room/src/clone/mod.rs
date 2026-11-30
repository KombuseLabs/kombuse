//! A public GitHub repository cloned into a tree that preparation imports
//! as a project, with its `.git` (`room-clone/1`).
//!
//! The clone runs in a microVM of its own, never with the host's `git`: a
//! repository's configuration, hooks and filters are its author's code. The
//! run's one way out is an egress to `github.com:443`, so it holds no token
//! and reaches only public repositories. It fetches the asked reference at
//! depth 1 without tags, checks every object (`transfer.fsckObjects`), runs
//! no hook, speaks HTTPS only, and checks the commit out detached. Its tree
//! comes back as the run's tree output and is put in place whole:
//!
//! ```text
//! <destination>/
//!   clone.json   room-clone/1: the origin and the tree's digest
//!   tree/        the checked-out files and .git
//!   run/         the clone run's directory, its evidence
//! ```
//!
//! Until `clone.json` is there, nothing is: the directory is made beside
//! the destination and renamed onto it last, so an interrupted clone is
//! never a source. Submodules and Git LFS objects are not fetched; the
//! record says whether the tree names submodules.

use anyhow::{Context, Result, bail, ensure};
use microvm::backend::{Backend, Prepared as _, prepare};
use microvm::result::{Outcome, RunResult};
use microvm::spec::{Egress, Machine, Root, Spec, Tree, User, WaysOut};
use room::import::Origin;
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// The format of `clone.json`.
pub const FORMAT: &str = "room-clone/1";
/// The record's file name in a clone's directory.
pub const RECORD: &str = "clone.json";
/// What the clone run's egress lets through.
pub const HOSTS: &[&str] = &["github.com:443"];
/// The clone run's image recipe (`images/git.Dockerfile`), for linux/amd64
/// guests; [`recipe`] gives it for the host's guests.
pub const RECIPE: &str = include_str!("../../images/git.Dockerfile");

/// [`RECIPE`] for `guest`: the same pinned index digest, whose image has a
/// variant for each platform, and the same Debian snapshot, with only the
/// platform changed.
pub fn recipe(guest: room::platform::Guest) -> String {
    RECIPE.replace(
        "FROM --platform=linux/amd64 ",
        &format!("FROM --platform={} ", guest.docker_platform),
    )
}
/// The clone run's script, for `sh -c`: `$1` is the URL, `$2` the reference
/// (`HEAD` for the default branch), `$3` the tree. Its last line on standard
/// output is `room-head <commit> <tree>`.
pub const SCRIPT: &str = r#"set -eu
url=$1
ref=$2
tree=$3
git -c init.defaultBranch=main init -q --template= "$tree"
cd "$tree"
git remote add origin "$url"
git -c transfer.fsckObjects=true -c core.hooksPath=/dev/null \
  -c protocol.allow=never -c protocol.https.allow=always \
  fetch -q --depth 1 --no-tags origin "$ref"
git -c core.hooksPath=/dev/null -c advice.detachedHead=false \
  checkout -q --detach FETCH_HEAD
echo "room-head $(git rev-parse HEAD) $(git rev-parse 'HEAD^{tree}')"
"#;
/// The clone run's time limit.
pub const TIMEOUT_MS: u64 = 600_000;
/// The clone run's job drive, in MiB: room's import takes at most 256 MiB,
/// and the clone holds its files twice, checked out and packed in `.git`.
pub const DISK_MIB: u64 = 2048;
const HEAD_LINE: &str = "room-head ";
/// Where the guest's tree lies, microvm's default.
const GUEST_TREE: &str = "/job/tree";

/// A repository on GitHub, parsed from its URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    /// The owner, a user or an organisation.
    pub owner: String,
    /// The repository's name.
    pub name: String,
}

impl Repository {
    /// The repository a URL names: `https://github.com/<owner>/<name>`, with
    /// or without `.git` and a trailing slash, and nothing else.
    ///
    /// ```
    /// let repo = room::clone::Repository::parse("https://github.com/owner/name.git").unwrap();
    /// assert_eq!(repo.url(), "https://github.com/owner/name.git");
    /// assert!(room::clone::Repository::parse("http://github.com/owner/name").is_err());
    /// ```
    pub fn parse(url: &str) -> Result<Repository> {
        let rest = url
            .strip_prefix("https://github.com/")
            .context("only https://github.com/<owner>/<name> can be cloned")?;
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let rest = rest.strip_suffix(".git").unwrap_or(rest);
        let (owner, name) = rest
            .split_once('/')
            .context("the URL names no repository: https://github.com/<owner>/<name>")?;
        // GitHub's rules: an owner is letters, digits and inner hyphens, at
        // most 39; a name is letters, digits, `.`, `_` and `-`, at most 100.
        ensure!(
            !owner.is_empty()
                && owner.len() <= 39
                && owner
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !owner.starts_with('-')
                && !owner.ends_with('-'),
            "invalid repository owner {owner:?}"
        );
        ensure!(
            !name.is_empty()
                && name.len() <= 100
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                && name != "."
                && name != "..",
            "invalid repository name {name:?}"
        );
        Ok(Repository {
            owner: owner.into(),
            name: name.into(),
        })
    }

    /// The URL the clone fetches from.
    pub fn url(&self) -> String {
        format!("https://github.com/{}/{}.git", self.owner, self.name)
    }
}

/// Check a branch, tag or commit as the clone takes it: what
/// `git check-ref-format` allows, narrowed to `A-Z a-z 0-9 . _ / -`, at most
/// 255 bytes, never starting with `-`.
///
/// ```
/// assert!(room::clone::check_reference("release/1.2").is_ok());
/// assert!(room::clone::check_reference("--upload-pack=x").is_err());
/// ```
pub fn check_reference(reference: &str) -> Result<()> {
    ensure!(
        !reference.is_empty()
            && reference.len() <= 255
            && reference
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
            && !reference.starts_with(['-', '/', '.'])
            && !reference.ends_with(['/', '.'])
            && !reference.ends_with(".lock")
            && !reference.contains("..")
            && !reference.contains("//")
            && !reference.contains("/."),
        "invalid reference {reference:?}"
    );
    Ok(())
}

/// What to clone.
#[derive(Clone, Debug)]
pub struct Request {
    /// The repository.
    pub repository: Repository,
    /// The branch, tag or commit; absent: the default branch.
    pub reference: Option<String>,
}

impl Request {
    /// A request from a URL and an optional reference, both checked.
    pub fn new(url: &str, reference: Option<&str>) -> Result<Request> {
        let repository = Repository::parse(url)?;
        if let Some(reference) = reference {
            check_reference(reference)?;
        }
        Ok(Request {
            repository,
            reference: reference.map(str::to_string),
        })
    }
}

/// The record of a clone (`clone.json`, [`FORMAT`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// [`FORMAT`].
    pub format: String,
    /// Where the tree came from.
    pub origin: Origin,
    /// The tree's digest, microvm's (`microvm::tree`), `.git` included.
    pub tree_sha256: String,
    /// Whether the tree has a `.gitmodules`; its submodules were not fetched.
    pub submodules: bool,
}

/// A clone in its directory.
#[derive(Clone, Debug)]
pub struct Clone {
    /// The clone's directory.
    pub directory: PathBuf,
    /// Its record.
    pub record: Record,
}

impl Clone {
    /// The tree to prepare as the project, with [`Record::origin`].
    pub fn tree(&self) -> PathBuf {
        self.directory.join("tree")
    }

    /// Read a clone's directory and check that its tree still has the
    /// digest its record names.
    pub fn read(directory: &Path) -> Result<Clone> {
        let directory = std::path::absolute(directory)?;
        let text = fs::read(directory.join(RECORD))
            .with_context(|| format!("{} is not a clone", directory.display()))?;
        ensure!(text.len() <= 64 * 1024, "{RECORD} is too large");
        let record: Record = serde_json::from_slice(&text)?;
        ensure!(record.format == FORMAT, "unsupported clone record format");
        let tree = microvm::tree::identify(&directory.join("tree"))?;
        ensure!(
            tree.sha256 == record.tree_sha256,
            "the clone's tree changed since it was cloned"
        );
        Ok(Clone { directory, record })
    }
}

/// The clone run's spec on the image `image`.
pub fn spec(request: &Request, image: microvm::Artifact) -> Spec {
    let mut spec = Spec::new(
        Machine {
            cpus: 2,
            memory_mib: 1024,
        },
        Root::Image {
            image,
            layers: vec![],
            keep_upper: None,
        },
        vec![
            "/bin/sh".into(),
            "-c".into(),
            SCRIPT.into(),
            "room-clone".into(),
            request.repository.url(),
            request.reference.clone().unwrap_or_else(|| "HEAD".into()),
            GUEST_TREE.into(),
        ],
        "/",
        TIMEOUT_MS,
    );
    spec.command.env = [
        ("PATH", microvm::image::DEFAULT_PATH),
        ("HOME", "/tmp"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("LC_ALL", "C"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect();
    // Not root: the tree is the command user's, and git refuses a tree
    // another user owns.
    spec.command.user = Some(User {
        uid: 1000,
        gid: 1000,
    });
    spec.tree = Some(Tree {
        input: None,
        at: None,
        exclude: vec![],
        output: true,
    });
    spec.disk_mib = Some(DISK_MIB);
    spec.ways_out = WaysOut {
        ports: vec![],
        egress: Some(Egress {
            allow: HOSTS.iter().map(|h| h.to_string()).collect(),
            learn: false,
        }),
    };
    spec
}

/// Clone `request` into `destination`, which must not exist, on `backend`;
/// the image is built from [`recipe`] for this host's guests into `images`
/// when it is not there.
pub async fn clone<B: Backend + Sync>(
    backend: &B,
    images: &Path,
    request: &Request,
    destination: &Path,
) -> Result<Clone> {
    clone_with(
        backend,
        Path::new("mksquashfs"),
        images,
        request,
        destination,
    )
    .await
}

/// [`clone`], with its image packed by the program `mksquashfs` (the
/// setup's pinned one, `microvm::backends::Setup::mksquashfs_program`).
pub async fn clone_with<B: Backend + Sync>(
    backend: &B,
    mksquashfs: &Path,
    images: &Path,
    request: &Request,
    destination: &Path,
) -> Result<Clone> {
    let destination = std::path::absolute(destination)?;
    let images = &std::path::absolute(images)?;
    ensure!(
        !destination.exists(),
        "{} exists already",
        destination.display()
    );
    let parent = destination
        .parent()
        .context("the destination has no parent")?;
    let name = destination
        .file_name()
        .and_then(|n| n.to_str())
        .context("the destination needs a UTF-8 name")?;
    let guest = room::platform::Guest::host()
        .with_context(|| format!("no clone on {}", room::platform::host_name()))?;
    let recipe = microvm::image::Recipe {
        name: "room-git".into(),
        text: recipe(guest),
    };
    let (image, _) = microvm::image::build_with(&recipe, images, backend, mksquashfs).await?;
    let partial = parent.join(format!(".{name}.partial-{}", room::rpc::nonce()?));
    fs::DirBuilder::new().mode(0o700).create(&partial)?;
    let run = partial.join("run");
    let mut spec = spec(request, image.artifact(images));
    // Listed as the clone it makes; a name no owner can carry lists it unowned.
    let owner = microvm::spec::Owner::new("room", "clone", name)
        .labelled(&format!("clone {}", request.repository.url()));
    spec.owner = owner.validate().is_ok().then_some(owner);
    let prepared = match prepare(backend, spec, &run).await {
        Ok(prepared) => prepared,
        Err(err) => {
            // Nothing ran: no evidence to keep.
            let _ = fs::remove_dir_all(&partial);
            return Err(err.into());
        }
    };
    let result = prepared.run(std::future::pending()).await?;
    let record = finish(request, &result, &partial)
        .with_context(|| format!("the clone failed; its run is kept in {}", run.display()))?;
    fs::rename(&partial, &destination)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(Clone {
        directory: destination,
        record,
    })
}

/// Check the clone run's result in `partial/run`, move its tree to
/// `partial/tree` and write `partial/clone.json`.
pub fn finish(request: &Request, result: &RunResult, partial: &Path) -> Result<Record> {
    let run = partial.join("run");
    let stream = |name: &str| -> Result<String> {
        let path = run.join("out").join(name);
        let bytes = fs::read(&path).unwrap_or_default();
        let tail = &bytes[bytes.len().saturating_sub(4096)..];
        Ok(String::from_utf8_lossy(tail).into_owned())
    };
    if result.outcome != Outcome::Exited || result.exit_code != Some(0) {
        let stderr = stream("stderr")?;
        // GitHub asks for credentials for a repository it does not show,
        // missing or private alike.
        let hint = if stderr.contains("could not read Username") {
            " (the repository does not exist or is private; only public repositories are cloned)"
        } else {
            ""
        };
        bail!(
            "the clone run ended {:?} with {:?}: {}{hint}",
            result.outcome,
            result.exit_code,
            stderr.trim()
        );
    }
    let stdout = stream("stdout")?;
    let mut heads = stdout.lines().filter_map(|l| l.strip_prefix(HEAD_LINE));
    let (Some(head), None) = (heads.next(), heads.next()) else {
        bail!("the clone run reported no single {HEAD_LINE:?} line");
    };
    let object = |s: &str| (s.len() == 40 || s.len() == 64) && room::rpc::hex(s, s.len());
    let (commit, tree) = head
        .split_once(' ')
        .filter(|(c, t)| object(c) && object(t))
        .context("the clone run reported an invalid head line")?;
    let reported = result
        .tree_sha256
        .as_deref()
        .with_context(|| match &result.reason {
            // On a Mac: names that differ only in case, listed.
            Some(reason) => format!("the clone run returned no tree: {reason}"),
            None => "the clone run returned no tree".to_owned(),
        })?;
    let target = partial.join("tree");
    fs::rename(run.join("out/tree"), &target).context("the clone run's tree")?;
    ensure!(target.join(".git").is_dir(), "the clone has no .git");
    let identity = microvm::tree::identify(&target)?;
    ensure!(
        identity.sha256 == reported,
        "the clone's tree is not the one the run returned"
    );
    let record = Record {
        format: FORMAT.into(),
        origin: Origin {
            url: request.repository.url(),
            reference: request.reference.clone(),
            commit: commit.into(),
            tree: tree.into(),
        },
        tree_sha256: identity.sha256,
        submodules: target.join(".gitmodules").exists(),
    };
    room::prepare::write(
        &partial.join(RECORD),
        &serde_json::to_vec_pretty(&record)?,
        0o600,
    )?;
    fs::File::open(partial)?.sync_all()?;
    Ok(record)
}

#[cfg(test)]
mod tests;
