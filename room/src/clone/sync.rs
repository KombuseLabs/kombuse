//! Offline-preserving repository sync packs (`room-sync-pack/1`).
//!
//! Fetches a target branch, tag or commit from a public HTTPS repository
//! inside an ephemeral egress-restricted microVM and emits a self-contained,
//! config-sanitized bare-repository tar archive (`sync.tar`, with no hooks and
//! no upstream remotes) plus its verified commit/tree identity. Callers can
//! then stream `sync.tar` into an offline workspace and apply it with
//! `git fetch --update-shallow`, keeping the workspace strictly offline.

use super::{
    DISK_MIB, GUEST_TREE, HEAD_LINE, MAX_ALLOW_HOSTS, Repository, TIMEOUT_MS, check_reference,
    missing_or_private_hint, recipe, validate_egress_host_port,
};
use anyhow::{Context, Result, bail, ensure};
use microvm::backend::{Backend, Prepared as _, prepare};
use microvm::result::{Outcome, RunResult};
use microvm::spec::{Egress, Machine, Root, Spec, Tree, User, WaysOut};
use room::import::Origin;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// The format of `sync.json`.
pub const SYNC_FORMAT: &str = "room-sync-pack/1";
/// The record's file name in a sync pack's directory.
pub const SYNC_RECORD: &str = "sync.json";
/// The tar archive file name inside the sync pack directory and guest tree.
pub const SYNC_ARCHIVE: &str = "sync.tar";
/// Maximum allowed shallow fetch depth.
pub const MAX_SYNC_DEPTH: u32 = 10_000;
/// Maximum allowed sync archive size (256 MiB, matching microvm's tree bound).
pub const MAX_SYNC_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// The sync fetch run's script, for `sh -c`:
/// `$1` is the URL, `$2` the reference (`HEAD` for the default branch),
/// `$3` the depth (`0` for full history, positive integer for `--depth`),
/// `$4` the output tree directory where `sync.tar` is written.
/// Its last line on standard output is `room-head <commit> <tree>`.
pub const SYNC_SCRIPT: &str = r#"set -eu
url=$1
ref=$2
depth=$3
out_dir=$4
work="${TMPDIR:-/tmp}/room-sync-work.$$"
trap 'rm -rf "$work"' EXIT
rm -rf "$work"
mkdir -p "$work" "$out_dir"
bare="$work/fetch.git"
git -c init.defaultBranch=main init -q --bare --template= "$bare"
cd "$bare"
git remote add origin "$url"
if [ "$depth" = "0" ]; then
  git -c transfer.fsckObjects=true -c core.hooksPath=/dev/null \
    -c protocol.allow=never -c protocol.https.allow=always \
    fetch -q --no-tags origin "$ref"
else
  git -c transfer.fsckObjects=true -c core.hooksPath=/dev/null \
    -c protocol.allow=never -c protocol.https.allow=always \
    fetch -q --depth "$depth" --no-tags origin "$ref"
fi
commit=$(git rev-parse 'FETCH_HEAD^{commit}')
tree=$(git rev-parse 'FETCH_HEAD^{tree}')
git update-ref refs/kai/sync "$commit"
git repack -a -d -q
stage="$work/stage/fetch.git"
mkdir -p "$stage/refs/kai"
printf 'ref: refs/kai/sync\n' > "$stage/HEAD"
printf '[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n' > "$stage/config"
printf '%s\n' "$commit" > "$stage/refs/kai/sync"
cp -R "$bare/objects" "$stage/objects"
if [ -f "$bare/shallow" ]; then
  cp "$bare/shallow" "$stage/shallow"
fi
tar -cf "$out_dir/sync.tar" -C "$work/stage" fetch.git
echo "room-head $commit $tree"
"#;

/// What to fetch into an offline-preserving sync pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncRequest {
    /// The public HTTPS repository.
    pub repository: Repository,
    /// The branch, tag or commit; absent: the default branch (`HEAD`).
    pub reference: Option<String>,
    /// Fetch depth (`Some(1)` by default; `None` fetches full history).
    pub depth: Option<u32>,
    /// Optional additional public `host:port` egress allowlist entries.
    pub allow_hosts: Vec<String>,
}

impl SyncRequest {
    /// Build a validated sync request with default depth `Some(1)`.
    pub fn new(url: &str, reference: Option<&str>) -> Result<Self> {
        Self::with_options(url, reference, Some(1), &[])
    }

    /// Build a validated sync request with explicit `depth` (`None` = full
    /// history, `Some(1..=MAX_SYNC_DEPTH)`) and optional extra egress hosts.
    pub fn with_options(
        url: &str,
        reference: Option<&str>,
        depth: Option<u32>,
        allow_hosts: &[String],
    ) -> Result<Self> {
        let repository = Repository::parse(url)?;
        if let Some(reference) = reference {
            check_reference(reference)?;
        }
        if let Some(d) = depth {
            ensure!(
                (1..=MAX_SYNC_DEPTH).contains(&d),
                "sync depth must be between 1 and {MAX_SYNC_DEPTH} (or omitted for full history)"
            );
        }
        ensure!(
            allow_hosts.len() <= MAX_ALLOW_HOSTS,
            "too many allow_hosts entries (at most {MAX_ALLOW_HOSTS})"
        );
        let mut normalized_hosts = BTreeSet::new();
        for host in allow_hosts {
            normalized_hosts.insert(validate_egress_host_port(host)?);
        }
        Ok(Self {
            repository,
            reference: reference.map(str::to_string),
            depth,
            allow_hosts: normalized_hosts.into_iter().collect(),
        })
    }

    /// Deduplicated egress allowlist for this sync fetch run.
    pub fn egress_hosts(&self) -> Vec<String> {
        let mut hosts = BTreeSet::new();
        hosts.insert(self.repository.egress_host());
        for host in &self.allow_hosts {
            hosts.insert(host.clone());
        }
        hosts.into_iter().collect()
    }
}

/// The persisted record of a fetched sync pack (`sync.json`, [`SYNC_FORMAT`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncRecord {
    /// [`SYNC_FORMAT`].
    pub format: String,
    /// Where the fetched objects came from, with resolved commit and tree OIDs.
    pub origin: Origin,
    /// Fetch depth used (`None` means full history).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// SHA-256 digest of `sync.tar` (64 lowercase hex).
    pub archive_sha256: String,
    /// Exact byte size of `sync.tar`.
    pub bytes: u64,
}

/// A verified sync pack in its directory.
#[derive(Clone, Debug)]
pub struct SyncPack {
    /// The sync pack's directory.
    pub directory: PathBuf,
    /// Its verified record.
    pub record: SyncRecord,
}

impl SyncPack {
    /// Path to `sync.tar` inside this pack's directory.
    pub fn archive(&self) -> PathBuf {
        self.directory.join(SYNC_ARCHIVE)
    }

    /// Read a sync pack's directory and verify `sync.tar` matches its SHA-256
    /// and byte size.
    pub fn read(directory: &Path) -> Result<Self> {
        let directory = std::path::absolute(directory)?;
        let text = fs::read(directory.join(SYNC_RECORD))
            .with_context(|| format!("{} is not a sync pack", directory.display()))?;
        ensure!(text.len() <= 64 * 1024, "{SYNC_RECORD} is too large");
        let record: SyncRecord = serde_json::from_slice(&text)?;
        ensure!(
            record.format == SYNC_FORMAT,
            "unsupported sync pack record format"
        );
        let archive = directory.join(SYNC_ARCHIVE);
        let meta = fs::symlink_metadata(&archive)
            .with_context(|| format!("missing {}", archive.display()))?;
        ensure!(meta.file_type().is_file(), "{SYNC_ARCHIVE} is not a file");
        ensure!(
            meta.len() == record.bytes,
            "the sync pack archive size changed since it was fetched"
        );
        let actual = microvm::hash::sha256_file(&archive)?;
        ensure!(
            actual == record.archive_sha256,
            "the sync pack archive changed since it was fetched"
        );
        Ok(Self { directory, record })
    }
}

/// The sync fetch run's spec on `image`.
pub fn sync_spec(request: &SyncRequest, image: microvm::Artifact) -> Spec {
    let depth_arg = request
        .depth
        .map(|d| d.to_string())
        .unwrap_or_else(|| "0".into());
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
            SYNC_SCRIPT.into(),
            "room-sync".into(),
            request.repository.url(),
            request.reference.clone().unwrap_or_else(|| "HEAD".into()),
            depth_arg,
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

/// Fetch a verified sync pack for `request` into `destination`, which must not
/// exist, on `backend`.
pub async fn fetch_sync<B: Backend + Sync>(
    backend: &B,
    images: &Path,
    request: &SyncRequest,
    destination: &Path,
) -> Result<SyncPack> {
    fetch_sync_with(
        backend,
        Path::new("mksquashfs"),
        images,
        request,
        destination,
    )
    .await
}

/// [`fetch_sync`], with its image packed by `mksquashfs`.
pub async fn fetch_sync_with<B: Backend + Sync>(
    backend: &B,
    mksquashfs: &Path,
    images: &Path,
    request: &SyncRequest,
    destination: &Path,
) -> Result<SyncPack> {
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
        .with_context(|| format!("no sync fetch on {}", room::platform::host_name()))?;
    let recipe = microvm::image::Recipe {
        name: "room-git".into(),
        text: recipe(guest),
    };
    let (image, _) = microvm::image::build_with(&recipe, images, backend, mksquashfs).await?;
    let partial = parent.join(format!(".{name}.partial-{}", room::rpc::nonce()?));
    fs::DirBuilder::new().mode(0o700).create(&partial)?;
    let run = partial.join("run");
    let mut spec = sync_spec(request, image.artifact(images));
    let owner = microvm::spec::Owner::new("room", "sync", name)
        .labelled(&format!("sync {}", request.repository.url()));
    spec.owner = owner.validate().is_ok().then_some(owner);
    let prepared = match prepare(backend, spec, &run).await {
        Ok(prepared) => prepared,
        Err(err) => {
            let _ = fs::remove_dir_all(&partial);
            return Err(err.into());
        }
    };
    let result = prepared.run(std::future::pending()).await?;
    let record = finish_sync(request, &result, &partial).with_context(|| {
        format!(
            "the sync fetch failed; its run is kept in {}",
            run.display()
        )
    })?;
    fs::rename(&partial, &destination)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(SyncPack {
        directory: destination,
        record,
    })
}

/// Check the sync fetch run's result in `partial/run`, move `sync.tar` to
/// `partial/sync.tar`, and write `partial/sync.json`.
pub fn finish_sync(
    request: &SyncRequest,
    result: &RunResult,
    partial: &Path,
) -> Result<SyncRecord> {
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
            "the sync fetch run ended {:?} with {:?}: {}{hint}",
            result.outcome,
            result.exit_code,
            stderr.trim()
        );
    }
    let stdout = stream("stdout")?;
    let mut heads = stdout.lines().filter_map(|l| l.strip_prefix(HEAD_LINE));
    let (Some(head), None) = (heads.next(), heads.next()) else {
        bail!("the sync fetch run reported no single {HEAD_LINE:?} line");
    };
    let object = |s: &str| (s.len() == 40 || s.len() == 64) && room::rpc::hex(s, s.len());
    let (commit, tree) = head
        .split_once(' ')
        .filter(|(c, t)| object(c) && object(t))
        .context("the sync fetch run reported an invalid head line")?;
    let reported = result
        .tree_sha256
        .as_deref()
        .with_context(|| match &result.reason {
            Some(reason) => format!("the sync fetch run returned no output: {reason}"),
            None => "the sync fetch run returned no output".to_owned(),
        })?;
    let out_tree = run.join("out/tree");
    let identity = microvm::tree::identify(&out_tree)?;
    ensure!(
        identity.sha256 == reported,
        "the sync fetch output is not the one the run returned"
    );
    let src_archive = out_tree.join(SYNC_ARCHIVE);
    let meta = fs::symlink_metadata(&src_archive).context("the sync fetch produced no archive")?;
    ensure!(
        meta.file_type().is_file(),
        "the sync fetch archive is not a regular file"
    );
    let bytes = meta.len();
    ensure!(
        bytes > 0 && bytes <= MAX_SYNC_ARCHIVE_BYTES,
        "the sync fetch archive size ({bytes} bytes) is out of bounds"
    );
    let target = partial.join(SYNC_ARCHIVE);
    fs::rename(&src_archive, &target).context("moving sync archive")?;
    let archive_sha256 = microvm::hash::sha256_file(&target)?;
    let record = SyncRecord {
        format: SYNC_FORMAT.into(),
        origin: Origin {
            path: None,
            url: request.repository.url(),
            reference: request.reference.clone(),
            commit: commit.into(),
            tree: tree.into(),
        },
        depth: request.depth,
        archive_sha256,
        bytes,
    };
    room::prepare::write(
        &partial.join(SYNC_RECORD),
        &serde_json::to_vec_pretty(&record)?,
        0o600,
    )?;
    fs::File::open(partial)?.sync_all()?;
    Ok(record)
}
