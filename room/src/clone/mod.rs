//! Public HTTPS Git repositories cloned into a tree that preparation imports
//! as a project, with their `.git` directories (`room-clone/1` for a single
//! root repository, `room-clone/2` for multiple repositories or explicit
//! subdirectories, and `room-sync-pack/1` for offline-preserving sync packs).
//!
//! Each clone runs in a microVM of its own, never with the host's `git`: a
//! repository's configuration, hooks and filters are its author's code. The
//! run's only way out is an egress allowlist restricted strictly to the
//! validated public HTTPS host(s) of the requested repository URLs (plus any
//! explicit public `allow_hosts`), so it holds no token and reaches only
//! public repositories. It fetches each asked reference at depth 1 without
//! tags, checks every object (`transfer.fsckObjects`), runs no hook, speaks
//! HTTPS only, and checks the commit out detached. Its tree comes back as the
//! run's tree output and is put in place whole:
//!
//! ```text
//! <destination>/
//!   clone.json   room-clone/1 or room-clone/2: the origin(s) and tree digest
//!   tree/        the checked-out files and .git (or <path>/.git per repo)
//!   run/         the clone run's directory, its evidence
//! ```
//!
//! Until `clone.json` is there, nothing is: the directory is made beside
//! the destination and renamed onto it last, so an interrupted clone is
//! never a source. Submodules and Git LFS objects are not fetched; the
//! record says whether each tree names submodules.

pub mod sync;

pub use sync::{
    MAX_SYNC_ARCHIVE_BYTES, MAX_SYNC_DEPTH, SYNC_ARCHIVE, SYNC_FORMAT, SYNC_RECORD, SYNC_SCRIPT,
    SyncPack, SyncRecord, SyncRequest, fetch_sync, fetch_sync_with, finish_sync, sync_spec,
};

use anyhow::{Context, Result, bail, ensure};
use microvm::backend::{Backend, Prepared as _, prepare};
use microvm::result::{Outcome, RunResult};
use microvm::spec::{Egress, Machine, Root, Spec, Tree, User, WaysOut};
use room::import::Origin;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// The format of single-repository `clone.json`.
pub const FORMAT: &str = "room-clone/1";
/// The format of multi-repository (or subdirectory) `clone.json`.
pub const MULTI_FORMAT: &str = "room-clone/2";
/// The record's file name in a clone's directory.
pub const RECORD: &str = "clone.json";
/// Default GitHub egress host, kept for backwards compatibility; clone specs
/// derive their egress allowlist dynamically from each parsed repository host.
pub const HOSTS: &[&str] = &["github.com:443"];
/// Maximum number of repositories in a single multi-repository clone.
pub const MAX_REPOS: usize = 16;
/// Maximum number of extra `allow_hosts` entries permitted on one request.
pub const MAX_ALLOW_HOSTS: usize = 32;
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

/// The single-repository clone run's script, for `sh -c`: `$1` is the URL,
/// `$2` the reference (`HEAD` for the default branch), `$3` the tree. Its
/// last line on standard output is `room-head <commit> <tree>`.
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

/// The multi-repository clone run's script, for `sh -c`: `$1` is the base
/// output tree directory, followed by triples `<url> <ref> <rel_path>` (with
/// `.` meaning the base tree root). For each index `i` (0-based), it prints
/// `room-repo-head <i> <commit> <tree>`.
pub const MULTI_SCRIPT: &str = r#"set -eu
base=$1
shift
i=0
while [ "$#" -ge 3 ]; do
  url=$1
  ref=$2
  rel=$3
  shift 3
  if [ "$rel" = "." ]; then
    target="$base"
  else
    target="$base/$rel"
  fi
  mkdir -p "$target"
  git -c init.defaultBranch=main init -q --template= "$target"
  git -C "$target" remote add origin "$url"
  git -C "$target" -c transfer.fsckObjects=true -c core.hooksPath=/dev/null \
    -c protocol.allow=never -c protocol.https.allow=always \
    fetch -q --depth 1 --no-tags origin "$ref"
  git -C "$target" -c core.hooksPath=/dev/null -c advice.detachedHead=false \
    checkout -q --detach FETCH_HEAD
  echo "room-repo-head $i $(git -C "$target" rev-parse HEAD) $(git -C "$target" rev-parse 'HEAD^{tree}')"
  i=$((i + 1))
done
if [ "$#" -ne 0 ]; then
  echo "room-clone: invalid argument count" >&2
  exit 2
fi
"#;

/// The clone run's base time limit, in milliseconds.
pub const TIMEOUT_MS: u64 = 600_000;
/// Maximum time limit for a multi-repository clone run, in milliseconds.
pub const MAX_MULTI_TIMEOUT_MS: u64 = 1_800_000;
/// The clone run's default job drive, in MiB: room's import takes at most
/// 256 MiB, and the clone holds its files twice, checked out and packed in `.git`.
pub const DISK_MIB: u64 = 2048;
/// Maximum sparse job drive size for multi-repository clones, in MiB.
pub const MAX_MULTI_DISK_MIB: u64 = 8192;
pub(crate) const HEAD_LINE: &str = "room-head ";
const REPO_HEAD_LINE: &str = "room-repo-head ";
/// Where the guest's tree lies, microvm's default.
pub(crate) const GUEST_TREE: &str = "/job/tree";

const RESERVED_LOCAL_TLDS: &[&str] = &[
    "localhost",
    "local",
    "localdomain",
    "internal",
    "lan",
    "home",
    "corp",
    "intranet",
    "arpa",
    "localnet",
];

/// Validate a public ASCII DNS host name (at least two labels, no IP literals
/// including shorthand/octal/hex IPv4, no trailing dot, no localhost/local/internal
/// names) and return its lowercase canonical form.
pub fn validate_public_host(host: &str) -> Result<String> {
    ensure!(
        !host.is_empty() && host.len() <= 253,
        "invalid host {host:?}: must be 1..=253 bytes"
    );
    ensure!(
        host.is_ascii()
            && !host
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace()),
        "invalid host {host:?}: must be printable ASCII"
    );
    ensure!(
        !host.starts_with('.') && !host.ends_with('.'),
        "invalid host {host:?}: leading or trailing dot is not allowed"
    );
    let lower = host.to_ascii_lowercase();
    ensure!(
        lower.parse::<std::net::IpAddr>().is_err(),
        "invalid host {host:?}: IP literals are not allowed"
    );
    let labels: Vec<&str> = lower.split('.').collect();
    ensure!(
        labels.len() >= 2,
        "invalid host {host:?}: must be a public domain with at least two labels"
    );
    for label in &labels {
        ensure!(
            !label.is_empty() && label.len() <= 63,
            "invalid host {host:?}: invalid DNS label"
        );
        ensure!(
            !label.starts_with('-') && !label.ends_with('-'),
            "invalid host {host:?}: DNS label cannot start or end with '-'"
        );
        ensure!(
            label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid host {host:?}: DNS label contains invalid characters"
        );
    }
    let tld = labels.last().copied().unwrap_or("");
    ensure!(
        !RESERVED_LOCAL_TLDS.contains(&tld),
        "invalid host {host:?}: local or internal domain `.{tld}` is not allowed"
    );
    // IANA public TLDs are either >= 2 ASCII letters or punycode (`xn--...`).
    // Rejecting numeric/mixed TLDs also blocks dotted-quad, shorthand, octal,
    // and hex IPv4 forms (`127.0.0.1`, `127.1`, `0177.0.0.1`, `0x7f.0x1`).
    let alpha_tld = tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_lowercase());
    let punycode_tld = tld.starts_with("xn--") && tld.len() > 4;
    ensure!(
        alpha_tld || punycode_tld,
        "invalid host {host:?}: numeric or non-public TLD is not allowed"
    );
    Ok(lower)
}

fn parse_port(raw: &str) -> Result<u16> {
    ensure!(
        !raw.is_empty() && !raw.starts_with('0') && raw.bytes().all(|b| b.is_ascii_digit()),
        "invalid port {raw:?}"
    );
    let port: u16 = raw
        .parse()
        .with_context(|| format!("invalid port {raw:?}"))?;
    ensure!(port > 0, "invalid port {raw:?}");
    Ok(port)
}

/// Validate a public egress allowlist entry (`host:port` or `*.domain:port`,
/// where `domain` has at least two public labels and `port` is `1..=65535`).
pub fn validate_egress_host_port(entry: &str) -> Result<String> {
    ensure!(
        !entry.is_empty()
            && entry.len() <= 264
            && entry.is_ascii()
            && !entry
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace()),
        "invalid egress host {entry:?}"
    );
    let (host, port_raw) = entry
        .split_once(':')
        .with_context(|| format!("egress entry {entry:?} must be host:port"))?;
    ensure!(
        !port_raw.contains(':'),
        "egress entry {entry:?} must be host:port"
    );
    let port = parse_port(port_raw)?;
    if let Some(rest) = host.strip_prefix("*.") {
        let domain = validate_public_host(rest)?;
        Ok(format!("*.{domain}:{port}"))
    } else {
        let domain = validate_public_host(host)?;
        Ok(format!("{domain}:{port}"))
    }
}

/// Validate a relative subdirectory path for a repository in a workspace
/// (`1..=128` bytes, `1..=4` clean POSIX components, none excluded by room's
/// clone import policy or named `.git`).
pub fn check_repo_path(path: &str) -> Result<String> {
    ensure!(
        !path.is_empty()
            && path.len() <= 128
            && !path.starts_with('/')
            && !path.ends_with('/')
            && !path.contains(['\\', '\0'])
            && !path
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace()),
        "invalid repository directory path {path:?}"
    );
    let parts: Vec<&str> = path.split('/').collect();
    ensure!(
        (1..=4).contains(&parts.len()),
        "repository directory path {path:?} must have 1 to 4 components"
    );
    for comp in &parts {
        ensure!(
            !comp.is_empty()
                && comp.len() <= 64
                && comp
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                && *comp != "."
                && *comp != ".."
                && *comp != ".git"
                && !comp.starts_with('-'),
            "invalid repository directory component {comp:?} in {path:?}"
        );
        ensure!(
            !room::import::is_excluded_name(comp, true),
            "repository directory {comp:?} in {path:?} is excluded by room import rules; choose an explicit directory alias"
        );
    }
    Ok(path.to_owned())
}

/// A public HTTPS Git repository (GitHub, GitLab including nested subgroups,
/// Codeberg, Bitbucket, or any public self-hosted HTTPS Git server), parsed
/// from its URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    /// Normalized lowercase public DNS host (for example `github.com`, `gitlab.com`).
    pub host: String,
    /// HTTPS port (`443` by default).
    pub port: u16,
    /// The owner or nested namespace path (for example `owner` or `group/subgroup`).
    pub owner: String,
    /// The repository's name (final path segment without `.git`).
    pub name: String,
}

impl Repository {
    /// Parse a public HTTPS Git repository URL:
    /// `https://<host>[:<port>]/<namespace...>/<name>`, with or without `.git`
    /// and a trailing slash, and nothing else (no credentials, query, fragment,
    /// percent escapes, or local/IP hosts).
    ///
    /// ```
    /// let gh = room::clone::Repository::parse("https://github.com/owner/name.git").unwrap();
    /// assert_eq!(gh.url(), "https://github.com/owner/name.git");
    /// assert_eq!(gh.egress_host(), "github.com:443");
    ///
    /// let gl = room::clone::Repository::parse("https://gitlab.com/group/sub/project").unwrap();
    /// assert_eq!(gl.url(), "https://gitlab.com/group/sub/project.git");
    /// assert_eq!(gl.owner, "group/sub");
    /// assert_eq!(gl.name, "project");
    /// assert_eq!(gl.egress_host(), "gitlab.com:443");
    ///
    /// assert!(room::clone::Repository::parse("http://github.com/owner/name").is_err());
    /// ```
    pub fn parse(url: &str) -> Result<Repository> {
        ensure!(
            url.len() <= 1024,
            "repository URL is too long (at most 1024 bytes)"
        );
        let rest = url
            .strip_prefix("https://")
            .context("only public https://<host>/<owner>/<name> repositories can be cloned")?;
        ensure!(
            !rest.is_empty()
                && rest.is_ascii()
                && !rest.bytes().any(|b| {
                    !(0x21..0x7f).contains(&b)
                        || matches!(b, b'?' | b'#' | b'\\' | b'@' | b'%' | b'[' | b']')
                }),
            "invalid repository URL {url:?}: credentials, queries, fragments, escapes and whitespace are not allowed"
        );
        let (authority, raw_path) = rest
            .split_once('/')
            .context("the URL names no repository: https://<host>/<owner>/<name>")?;
        ensure!(!authority.is_empty(), "missing host in repository URL");
        let (host_raw, port) = match authority.split_once(':') {
            Some((h, p)) => {
                ensure!(!p.contains(':'), "invalid authority {authority:?}");
                (h, parse_port(p)?)
            }
            None => (authority, 443),
        };
        let host = validate_public_host(host_raw)?;
        let path = raw_path.strip_suffix('/').unwrap_or(raw_path);
        let path = path.strip_suffix(".git").unwrap_or(path);
        ensure!(
            !path.is_empty() && path.len() <= 512,
            "the URL names no repository: https://<host>/<owner>/<name>"
        );
        let segments: Vec<&str> = path.split('/').collect();
        ensure!(
            segments.iter().all(|s| !s.is_empty()),
            "invalid repository path in {url:?}"
        );
        if host == "github.com" && port == 443 {
            ensure!(
                segments.len() == 2,
                "GitHub repository URLs must be https://github.com/<owner>/<name>"
            );
            let owner = segments[0];
            let name = segments[1];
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
            return Ok(Repository {
                host,
                port,
                owner: owner.into(),
                name: name.into(),
            });
        }

        // General public HTTPS Git hosts (GitLab nested subgroups, Codeberg,
        // Bitbucket, Gitea, Forgejo, self-hosted HTTPS).
        ensure!(
            (2..=20).contains(&segments.len()),
            "repository path must have 2 to 20 segments (<namespace...>/<name>)"
        );
        let (name, namespace) = segments
            .split_last()
            .context("the URL names no repository")?;
        for seg in namespace {
            ensure!(
                !seg.is_empty()
                    && seg.len() <= 100
                    && seg
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                    && *seg != "."
                    && *seg != ".."
                    && !seg.starts_with(['-', '.'])
                    && !seg.ends_with(['-', '.'])
                    && !seg.ends_with(".git"),
                "invalid repository namespace segment {seg:?}"
            );
        }
        ensure!(
            !name.is_empty()
                && name.len() <= 100
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                && *name != "."
                && *name != ".."
                && !name.starts_with('-')
                && !name.ends_with(".git"),
            "invalid repository name {name:?}"
        );
        Ok(Repository {
            host,
            port,
            owner: namespace.join("/"),
            name: (*name).into(),
        })
    }

    /// The canonical HTTPS URL the clone fetches from.
    pub fn url(&self) -> String {
        if self.port == 443 {
            format!("https://{}/{}/{}.git", self.host, self.owner, self.name)
        } else {
            format!(
                "https://{}:{}/{}/{}.git",
                self.host, self.port, self.owner, self.name
            )
        }
    }

    /// The `host:port` egress rule required to reach this repository.
    pub fn egress_host(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// A filesystem-safe lowercase directory slug for this repository.
    pub fn slug(&self) -> String {
        let owner_part = self.owner.replace('/', "-");
        let raw = if self.host == "github.com" && self.port == 443 {
            format!("{owner_part}-{}", self.name)
        } else {
            let host_prefix = self.host.split('.').next().unwrap_or(&self.host);
            format!("{host_prefix}-{owner_part}-{}", self.name)
        };
        let mut slug: String = raw
            .to_ascii_lowercase()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '-'
                }
            })
            .take(96)
            .collect();
        while slug.starts_with(['-', '.']) {
            slug.remove(0);
        }
        if slug.is_empty() { "repo".into() } else { slug }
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

/// One repository entry for a multi-repository clone request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoSpec {
    /// The parsed public HTTPS repository.
    pub repository: Repository,
    /// Optional branch, tag or commit; absent fetches the default branch.
    pub reference: Option<String>,
    /// Optional relative subdirectory inside the workspace tree.
    pub path: Option<String>,
}

/// Parse a CLI repository specification `<URL>[@<REF>][=<DIR>]`.
///
/// ```
/// let spec = room::clone::parse_repo_spec("https://gitlab.com/acme/sub/web@v1.2=frontend").unwrap();
/// assert_eq!(spec.repository.url(), "https://gitlab.com/acme/sub/web.git");
/// assert_eq!(spec.reference.as_deref(), Some("v1.2"));
/// assert_eq!(spec.path.as_deref(), Some("frontend"));
/// ```
pub fn parse_repo_spec(raw: &str) -> Result<RepoSpec> {
    let after_scheme = raw
        .strip_prefix("https://")
        .context("repository spec must start with https://")?;
    let first_slash = after_scheme
        .find('/')
        .context("the URL names no repository: https://<host>/<owner>/<name>")?;
    let path_start = "https://".len() + first_slash;
    let authority_part = &raw[..path_start];
    let tail = &raw[path_start..];
    ensure!(
        !authority_part.contains('@') && !authority_part.contains('='),
        "credentials or '=' in URL authority are not allowed: {raw:?}"
    );
    let (tail_no_dir, path) = match tail.split_once('=') {
        Some((before, after)) => {
            ensure!(
                !after.contains('='),
                "invalid repository spec {raw:?}: multiple '=' separators"
            );
            ensure!(
                !after.contains('@'),
                "invalid repository spec {raw:?}: place @<ref> before =<dir>"
            );
            (before, Some(check_repo_path(after)?))
        }
        None => (tail, None),
    };
    let (url_path, reference) = match tail_no_dir.split_once('@') {
        Some((before, after)) => {
            ensure!(
                !after.contains('@'),
                "invalid repository spec {raw:?}: multiple '@' separators"
            );
            check_reference(after)?;
            (before, Some(after.to_owned()))
        }
        None => (tail_no_dir, None),
    };
    let url = format!("{authority_part}{url_path}");
    let repository = Repository::parse(&url)?;
    Ok(RepoSpec {
        repository,
        reference,
        path,
    })
}

/// What to clone (single repository).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The repository.
    pub repository: Repository,
    /// The branch, tag or commit; absent: the default branch.
    pub reference: Option<String>,
    /// Optional additional public `host:port` egress allowlist entries.
    pub allow_hosts: Vec<String>,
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
            allow_hosts: Vec::new(),
        })
    }

    /// Add validated extra public `host:port` egress allowlist entries.
    pub fn with_allow_hosts(mut self, allow_hosts: &[String]) -> Result<Self> {
        ensure!(
            allow_hosts.len() <= MAX_ALLOW_HOSTS,
            "too many allow_hosts entries (at most {MAX_ALLOW_HOSTS})"
        );
        let mut set = BTreeSet::new();
        for host in allow_hosts {
            set.insert(validate_egress_host_port(host)?);
        }
        self.allow_hosts = set.into_iter().collect();
        Ok(self)
    }

    /// Deduplicated egress allowlist for this clone run.
    pub fn egress_hosts(&self) -> Vec<String> {
        let mut hosts = BTreeSet::new();
        hosts.insert(self.repository.egress_host());
        for host in &self.allow_hosts {
            hosts.insert(host.clone());
        }
        hosts.into_iter().collect()
    }
}

/// What to clone when initializing one or more repositories into a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiRequest {
    /// Normalized repository entries (`1..=MAX_REPOS`). For single-root mode,
    /// `repos.len() == 1` and `repos[0].path` is `None`. Otherwise every entry
    /// has a validated, collision-free `Some(path)`.
    pub repos: Vec<RepoSpec>,
    /// Optional additional public `host:port` egress allowlist entries.
    pub allow_hosts: Vec<String>,
}

impl MultiRequest {
    /// Build and validate a multi-repository clone request.
    ///
    /// A single repository without an explicit `path` stays in root mode
    /// (`path: None`, producing `room-clone/1`). Multiple repositories (or a
    /// single repository with an explicit `path`) place each repository into a
    /// validated non-overlapping subdirectory (defaulting to its `name`).
    pub fn new(repos: Vec<RepoSpec>, allow_hosts: &[String]) -> Result<Self> {
        ensure!(
            !repos.is_empty() && repos.len() <= MAX_REPOS,
            "a clone request must name between 1 and {MAX_REPOS} repositories"
        );
        ensure!(
            allow_hosts.len() <= MAX_ALLOW_HOSTS,
            "too many allow_hosts entries (at most {MAX_ALLOW_HOSTS})"
        );
        let mut normalized_hosts = BTreeSet::new();
        for host in allow_hosts {
            normalized_hosts.insert(validate_egress_host_port(host)?);
        }
        let single_root = repos.len() == 1 && repos[0].path.is_none();
        let mut normalized = Vec::with_capacity(repos.len());
        let mut seen_parts: Vec<Vec<String>> = Vec::with_capacity(repos.len());
        for mut entry in repos {
            if let Some(reference) = &entry.reference {
                check_reference(reference)?;
            }
            if !single_root {
                let raw_path = match &entry.path {
                    Some(explicit) => explicit.as_str(),
                    None => entry.repository.name.as_str(),
                };
                let valid = check_repo_path(raw_path).with_context(|| {
                    format!(
                        "directory for {} ({raw_path:?}) is invalid; pass an explicit directory alias",
                        entry.repository.url()
                    )
                })?;
                let parts: Vec<String> = valid.split('/').map(str::to_owned).collect();
                for prev in &seen_parts {
                    let overlap = prev.len().min(parts.len());
                    ensure!(
                        prev[..overlap] != parts[..overlap],
                        "repository destination paths collide or overlap: {:?} and {:?}; specify an explicit directory alias",
                        valid,
                        prev.join("/")
                    );
                }
                seen_parts.push(parts);
                entry.path = Some(valid);
            }
            normalized.push(entry);
        }
        Ok(Self {
            repos: normalized,
            allow_hosts: normalized_hosts.into_iter().collect(),
        })
    }

    /// Whether this request clones a single repository into the workspace root.
    pub fn is_single_root(&self) -> bool {
        self.repos.len() == 1 && self.repos[0].path.is_none()
    }

    /// Deduplicated egress allowlist across all repositories and `allow_hosts`.
    pub fn egress_hosts(&self) -> Vec<String> {
        let mut hosts = BTreeSet::new();
        for entry in &self.repos {
            hosts.insert(entry.repository.egress_host());
        }
        for host in &self.allow_hosts {
            hosts.insert(host.clone());
        }
        hosts.into_iter().collect()
    }
}

/// The record of a single-repository clone (`clone.json`, [`FORMAT`]).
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

/// One repository entry in a [`MultiRecord`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoRecord {
    /// Where this repository came from (including its relative `path` when in
    /// a subdirectory).
    pub origin: Origin,
    /// Whether this repository tree has a `.gitmodules`; its submodules were
    /// not fetched.
    pub submodules: bool,
}

/// The record of a multi-repository (or subdirectory) clone (`clone.json`,
/// [`MULTI_FORMAT`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiRecord {
    /// [`MULTI_FORMAT`].
    pub format: String,
    /// The cloned repositories, in request order.
    pub repos: Vec<RepoRecord>,
    /// The combined tree's digest, microvm's (`microvm::tree`), `.git` included.
    pub tree_sha256: String,
}

/// A single-repository clone in its directory.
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

/// A single- or multi-repository clone in its directory.
#[derive(Clone, Debug)]
pub struct MultiClone {
    /// The clone's directory.
    pub directory: PathBuf,
    /// Its normalized multi-repository record (representing either
    /// `room-clone/1` or `room-clone/2`).
    pub record: MultiRecord,
}

impl MultiClone {
    /// The tree to prepare as the project.
    pub fn tree(&self) -> PathBuf {
        self.directory.join("tree")
    }

    /// Whether this clone is a single repository at the workspace root.
    pub fn is_single_root(&self) -> bool {
        self.record.repos.len() == 1 && self.record.repos[0].origin.path.is_none()
    }

    /// All repository origins recorded in this clone.
    pub fn origins(&self) -> Vec<Origin> {
        self.record.repos.iter().map(|r| r.origin.clone()).collect()
    }

    /// Read either a `room-clone/1` or `room-clone/2` clone directory and
    /// check that its tree still matches its recorded digest.
    pub fn read(directory: &Path) -> Result<MultiClone> {
        let directory = std::path::absolute(directory)?;
        let text = fs::read(directory.join(RECORD))
            .with_context(|| format!("{} is not a clone", directory.display()))?;
        ensure!(text.len() <= 256 * 1024, "{RECORD} is too large");
        let raw: serde_json::Value = serde_json::from_slice(&text)?;
        let format = raw
            .get("format")
            .and_then(serde_json::Value::as_str)
            .context("clone record is missing format")?;
        let record = match format {
            FORMAT => {
                let single: Record = serde_json::from_slice(&text)?;
                MultiRecord {
                    format: MULTI_FORMAT.into(),
                    repos: vec![RepoRecord {
                        origin: single.origin,
                        submodules: single.submodules,
                    }],
                    tree_sha256: single.tree_sha256,
                }
            }
            MULTI_FORMAT => serde_json::from_slice(&text)?,
            _ => bail!("unsupported clone record format {format:?}"),
        };
        let tree = microvm::tree::identify(&directory.join("tree"))?;
        ensure!(
            tree.sha256 == record.tree_sha256,
            "the clone's tree changed since it was cloned"
        );
        Ok(MultiClone { directory, record })
    }
}

pub(crate) fn missing_or_private_hint(stderr: &str) -> &'static str {
    if stderr.contains("could not read Username")
        || stderr.contains("Authentication failed")
        || stderr.contains("terminal prompts disabled")
    {
        " (the repository does not exist or is private; only public repositories are cloned)"
    } else {
        ""
    }
}

/// The single-repository clone run's spec on `image`.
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
            allow: request.egress_hosts(),
            learn: false,
        }),
    };
    spec
}

/// The multi-repository clone run's spec on `image`.
pub fn multi_spec(request: &MultiRequest, image: microvm::Artifact) -> Spec {
    let mut argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        MULTI_SCRIPT.into(),
        "room-clone-multi".into(),
        GUEST_TREE.into(),
    ];
    for entry in &request.repos {
        argv.push(entry.repository.url());
        argv.push(entry.reference.clone().unwrap_or_else(|| "HEAD".into()));
        argv.push(entry.path.clone().unwrap_or_else(|| ".".into()));
    }
    let extra_repos = request.repos.len().saturating_sub(1) as u64;
    let timeout_ms = TIMEOUT_MS
        .saturating_add(extra_repos.saturating_mul(120_000))
        .min(MAX_MULTI_TIMEOUT_MS);
    let disk_mib = DISK_MIB
        .max((request.repos.len() as u64).saturating_mul(1024))
        .min(MAX_MULTI_DISK_MIB);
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
        argv,
        "/",
        timeout_ms,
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
    spec.disk_mib = Some(disk_mib);
    spec.ways_out = WaysOut {
        ports: vec![],
        egress: Some(Egress {
            allow: request.egress_hosts(),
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

/// Clone one or more repositories described by `request` into `destination`,
/// which must not exist, on `backend`.
pub async fn clone_multi<B: Backend + Sync>(
    backend: &B,
    images: &Path,
    request: &MultiRequest,
    destination: &Path,
) -> Result<MultiClone> {
    clone_multi_with(
        backend,
        Path::new("mksquashfs"),
        images,
        request,
        destination,
    )
    .await
}

/// [`clone_multi`], with its image packed by `mksquashfs`.
pub async fn clone_multi_with<B: Backend + Sync>(
    backend: &B,
    mksquashfs: &Path,
    images: &Path,
    request: &MultiRequest,
    destination: &Path,
) -> Result<MultiClone> {
    if request.is_single_root() {
        let single_req = Request {
            repository: request.repos[0].repository.clone(),
            reference: request.repos[0].reference.clone(),
            allow_hosts: request.allow_hosts.clone(),
        };
        let cloned = clone_with(backend, mksquashfs, images, &single_req, destination).await?;
        return Ok(MultiClone {
            directory: cloned.directory,
            record: MultiRecord {
                format: MULTI_FORMAT.into(),
                repos: vec![RepoRecord {
                    origin: cloned.record.origin,
                    submodules: cloned.record.submodules,
                }],
                tree_sha256: cloned.record.tree_sha256,
            },
        });
    }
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
    let mut spec = multi_spec(request, image.artifact(images));
    let label = format!("clone {} repositories", request.repos.len());
    let owner = microvm::spec::Owner::new("room", "clone", name).labelled(&label);
    spec.owner = owner.validate().is_ok().then_some(owner);
    let prepared = match prepare(backend, spec, &run).await {
        Ok(prepared) => prepared,
        Err(err) => {
            let _ = fs::remove_dir_all(&partial);
            return Err(err.into());
        }
    };
    let result = prepared.run(std::future::pending()).await?;
    let record = finish_multi(request, &result, &partial)
        .with_context(|| format!("the clone failed; its run is kept in {}", run.display()))?;
    fs::rename(&partial, &destination)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(MultiClone {
        directory: destination,
        record,
    })
}

/// Check the single-repository clone run's result in `partial/run`, move its
/// tree to `partial/tree` and write `partial/clone.json`.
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
        let hint = missing_or_private_hint(&stderr);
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
            path: None,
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

/// Check a multi-repository clone run's result in `partial/run`, move its tree
/// to `partial/tree`, and write `partial/clone.json` (`room-clone/2`).
pub fn finish_multi(
    request: &MultiRequest,
    result: &RunResult,
    partial: &Path,
) -> Result<MultiRecord> {
    let run = partial.join("run");
    let stream = |name: &str| -> Result<String> {
        let path = run.join("out").join(name);
        let bytes = fs::read(&path).unwrap_or_default();
        let tail = &bytes[bytes.len().saturating_sub(4096)..];
        Ok(String::from_utf8_lossy(tail).into_owned())
    };
    if result.outcome != Outcome::Exited || result.exit_code != Some(0) {
        let stderr = stream("stderr")?;
        let hint = missing_or_private_hint(&stderr);
        bail!(
            "the clone run ended {:?} with {:?}: {}{hint}",
            result.outcome,
            result.exit_code,
            stderr.trim()
        );
    }
    let stdout = stream("stdout")?;
    let object = |s: &str| (s.len() == 40 || s.len() == 64) && room::rpc::hex(s, s.len());
    let mut parsed: BTreeMap<usize, (String, String)> = BTreeMap::new();
    for line in stdout
        .lines()
        .filter_map(|l| l.strip_prefix(REPO_HEAD_LINE))
    {
        let mut parts = line.split(' ');
        let idx_str = parts
            .next()
            .context("the clone run reported an invalid repo head line")?;
        let commit = parts
            .next()
            .context("the clone run reported an invalid repo head line")?;
        let tree = parts
            .next()
            .context("the clone run reported an invalid repo head line")?;
        ensure!(
            parts.next().is_none() && object(commit) && object(tree),
            "the clone run reported an invalid repo head line"
        );
        let idx: usize = idx_str
            .parse()
            .context("the clone run reported an invalid repo index")?;
        ensure!(
            idx < request.repos.len(),
            "the clone run reported an out-of-range repo index {idx}"
        );
        ensure!(
            parsed
                .insert(idx, (commit.to_owned(), tree.to_owned()))
                .is_none(),
            "the clone run reported duplicate repo index {idx}"
        );
    }
    ensure!(
        parsed.len() == request.repos.len(),
        "the clone run reported {} of {} repositories",
        parsed.len(),
        request.repos.len()
    );
    let reported = result
        .tree_sha256
        .as_deref()
        .with_context(|| match &result.reason {
            Some(reason) => format!("the clone run returned no tree: {reason}"),
            None => "the clone run returned no tree".to_owned(),
        })?;
    let target = partial.join("tree");
    fs::rename(run.join("out/tree"), &target).context("the clone run's tree")?;
    let identity = microvm::tree::identify(&target)?;
    ensure!(
        identity.sha256 == reported,
        "the clone's tree is not the one the run returned"
    );
    let mut repos = Vec::with_capacity(request.repos.len());
    for (idx, entry) in request.repos.iter().enumerate() {
        let (commit, tree) = parsed
            .remove(&idx)
            .context("missing parsed commit for cloned repository")?;
        let repo_root = match &entry.path {
            Some(rel) => target.join(rel),
            None => target.clone(),
        };
        ensure!(
            repo_root.join(".git").is_dir(),
            "cloned repository {} has no .git",
            entry.path.as_deref().unwrap_or(".")
        );
        repos.push(RepoRecord {
            origin: Origin {
                path: entry.path.clone(),
                url: entry.repository.url(),
                reference: entry.reference.clone(),
                commit,
                tree,
            },
            submodules: repo_root.join(".gitmodules").exists(),
        });
    }
    let record = MultiRecord {
        format: MULTI_FORMAT.into(),
        repos,
        tree_sha256: identity.sha256,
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
