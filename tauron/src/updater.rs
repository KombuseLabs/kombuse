//! Newer frontend packages from a package feed.
//!
//! The feed is an HTTP API with one route per package:
//!
//! - `GET <feed>/api/pkg/<author>/<name>/versions` →
//!   `{"versions":[{"version","channel","checksum":"sha256:…","archive_size",
//!   "signature","yanked","rollout","download_url",
//!   "manifest":{"minShellVersion"}}]}`; 404 means the package has not been
//!   published there.
//! - `download_url`, relative to the feed or absolute on the feed's origin
//!   (or one added with [`Updater::allow_origin`]), returns the package as
//!   a `.tar.gz` with `manifest.json` at its root.
//!
//! The feed and the downloads must use HTTPS; plain HTTP is accepted only
//! to this machine, for a test feed.
//!
//! [`spawn`] asks the feed for the newest stable version above the one
//! running and the embedded one that this shell can run, leaving out
//! yanked versions, versions marked bad (`frontend` module) and versions
//! whose `rollout` does not reach this installation (`rollout` module). It
//! downloads it and checks:
//!
//! - its size and SHA-256 against the feed entry,
//! - its minisign `signature` against the keys the app trusts
//!   ([`Updater::trust`]), with the package and version in the signed
//!   trusted comment (see the `signature` module),
//! - its tar entries: regular files and directories only, inside the
//!   target, within [`MAX_ENTRIES`], [`MAX_PATH_BYTES`] and [`MAX_DEPTH`],
//! - its manifest: the package's name and the feed's version, and
//!   whatever [`Frontends::accept`] checks.
//!
//! It extracts to `<base>/<version>/` and makes that version active from
//! the next start, on probation until its UI confirms it
//! ([`Selection::confirm`]); the running UI is never swapped. The running
//! version, the active one, the one it replaced and
//! [`Updater::keep_inactive`] others stay installed. When the active
//! version is yanked, it is marked bad and the one before it (or the
//! embedded frontend) becomes active. When the newest version needs a
//! newer shell, the status says so (`needs-shell`) unless an older one was
//! installed (`ready`).
//!
//! Installing, activating and pruning hold the lock on `<base>`, so two
//! instances of the app never install at once.
//!
//! Progress is the app state [`State`] and the event [`EVENT`], both
//! carrying a [`Status`].
//!
//! [`Selection::confirm`]: crate::Selection::confirm

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager, Runtime, Url};

use crate::disk;
use crate::frontend::{self, Active, Frontends, Selection, Versions};
use crate::net;
use crate::rollout;
use crate::signature::{self, Key};

/// The largest archive accepted, compressed or extracted.
pub const MAX_ARCHIVE_BYTES: u64 = 100 * 1024 * 1024;
/// The most entries an archive may hold.
pub const MAX_ENTRIES: usize = 20_000;
/// The longest path in an archive, in bytes.
pub const MAX_PATH_BYTES: usize = 512;
/// The deepest path in an archive, in components.
pub const MAX_DEPTH: usize = 32;
/// The largest versions response accepted.
const MAX_LISTING_BYTES: u64 = 4 * 1024 * 1024;

/// The event a UI listens to; its payload is a [`Status`].
pub const EVENT: &str = "frontend-update";

/// Where a check stands. Serialized with a `state` tag in kebab case
/// (`{"state":"ready","version":"0.2.0"}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Status {
    /// No check has started.
    #[default]
    Idle,
    /// Checks are turned off.
    Disabled,
    /// Asking the feed.
    Checking,
    /// Nothing newer on the feed.
    UpToDate,
    /// Nothing newer that this shell can run, but `version` needs a shell
    /// of at least `minShellVersion`.
    NeedsShell {
        /// The newest version on the feed.
        version: String,
        /// The oldest shell that runs it.
        #[serde(rename = "minShellVersion")]
        min_shell_version: String,
    },
    /// The frontend comes with the pending shell update, which embeds
    /// `version`; nothing is downloaded for it. Only the coordinated
    /// updates (`tauron::updates`) report this.
    ViaShell {
        /// The frontend version the new shell embeds.
        version: String,
    },
    /// Downloading `version`.
    Downloading {
        /// The version being downloaded.
        version: String,
    },
    /// Installed and active from the next start.
    Ready {
        /// The version installed.
        version: String,
    },
    /// The active version was withdrawn on the feed; `fallback` is served
    /// from the next start.
    Yanked {
        /// The withdrawn version.
        version: String,
        /// The version served instead.
        fallback: String,
    },
    /// The check failed.
    Failed {
        /// Why.
        error: String,
    },
}

/// Which package to look for, where, and what to accept.
#[derive(Debug, Clone)]
pub struct Updater {
    /// The package on the feed, `<author>/<name>`.
    pub package: String,
    /// The feed's base URL, without a trailing slash.
    pub feed: String,
    /// Where packages are installed and what makes one usable.
    pub frontends: Frontends,
    /// Installed versions kept besides the active, the running and the
    /// previous one, for rolling back.
    pub keep_inactive: usize,
    keys: Vec<Key>,
    unsigned: bool,
    origins: Vec<String>,
}

impl Updater {
    /// Look for `package` on `feed`, installing into `frontends`; two older
    /// versions are kept. Nothing is installed until the app trusts a key
    /// ([`trust`](Updater::trust)) or allows unsigned packages.
    pub fn new(package: impl Into<String>, feed: impl Into<String>, frontends: Frontends) -> Self {
        Self {
            package: package.into(),
            feed: feed.into().trim_end_matches('/').to_owned(),
            frontends,
            keep_inactive: 2,
            keys: Vec::new(),
            unsigned: false,
            origins: Vec::new(),
        }
    }

    /// Accept packages signed with `public_key`: base64 as
    /// `tauri signer generate` prints it, the minisign public key file's
    /// text, or its bare `RW…` line. Call it once per key; any of them
    /// verifies, so a new key can ship before packages are signed with it.
    ///
    /// # Errors
    ///
    /// When `public_key` is not a minisign public key.
    pub fn trust(mut self, public_key: &str) -> Result<Self, String> {
        self.keys.push(Key::parse(public_key)?);
        Ok(self)
    }

    /// Install packages without checking a signature. For tests and
    /// development feeds only; a key given with [`trust`](Updater::trust)
    /// still requires one.
    #[must_use]
    pub fn allow_unsigned(mut self) -> Self {
        self.unsigned = true;
        self
    }

    /// Also download from `url`'s origin (scheme, host and port), e.g. a
    /// storage host the feed links to.
    ///
    /// # Errors
    ///
    /// When `url` is not a URL, or neither HTTPS nor HTTP to this machine.
    pub fn allow_origin(mut self, url: &str) -> Result<Self, String> {
        let url = Url::parse(url).map_err(|e| format!("{url}: {e}"))?;
        net::require_secure(&url)?;
        self.origins.push(url.origin().ascii_serialization());
        Ok(self)
    }

    /// The package's name, without its author.
    fn name(&self) -> &str {
        self.package.rsplit('/').next().unwrap_or(&self.package)
    }

    fn feed_url(&self) -> Result<Url, String> {
        let url = Url::parse(&self.feed).map_err(|e| format!("feed {}: {e}", self.feed))?;
        net::require_secure(&url)?;
        Ok(url)
    }
}

/// The app state of the updater: its settings, the version running and the
/// last [`Status`]. `app.manage(State::new(…))` before [`spawn`].
#[derive(Debug)]
pub struct State {
    updater: Updater,
    running: String,
    status: Mutex<Status>,
}

impl State {
    /// The updater for a shell that serves `selection`.
    #[must_use]
    pub fn new(updater: Updater, selection: &Selection) -> Self {
        Self {
            updater,
            running: selection.version().to_owned(),
            status: Mutex::new(Status::Idle),
        }
    }

    /// The last status.
    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

/// Check the feed in the background; never blocks. Does nothing while a
/// check runs or without a managed [`State`].
pub fn spawn<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<State>() else {
        return;
    };
    {
        let Ok(mut status) = state.status.lock() else {
            return;
        };
        if matches!(*status, Status::Checking | Status::Downloading { .. }) {
            return;
        }
        *status = Status::Checking;
    }
    let _ = app.emit(EVENT, Status::Checking);
    let updater = state.updater.clone();
    let running = state.running.clone();
    let app = app.clone();
    std::thread::spawn(move || {
        let versions = updater.frontends.versions.clone();
        let status = match fetch(&updater).and_then(|entries| {
            apply(&updater, &versions, &running, &entries, |v| {
                set(&app, Status::Downloading { version: v.into() });
            })
        }) {
            Ok(outcome) => outcome.status(),
            Err(error) => {
                log::warn!("frontend update failed: {error}");
                Status::Failed { error }
            }
        };
        set(&app, status);
    });
}

/// Record that checks are turned off.
pub fn disable<R: Runtime>(app: &AppHandle<R>) {
    set(app, Status::Disabled);
}

fn set<R: Runtime>(app: &AppHandle<R>, status: Status) {
    if let Some(state) = app.try_state::<State>()
        && let Ok(mut current) = state.status.lock()
    {
        *current = status.clone();
    }
    let _ = app.emit(EVENT, status);
}

#[derive(Debug, Deserialize)]
struct VersionsResponse {
    versions: Vec<FeedVersion>,
}

/// One version as the feed lists it.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct FeedVersion {
    version: String,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    checksum: Option<String>,
    #[serde(default)]
    archive_size: Option<u64>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    yanked: bool,
    #[serde(default)]
    rollout: Option<u64>,
    download_url: String,
    #[serde(default)]
    manifest: Option<FeedManifest>,
}

/// The part of the feed's stored manifest needed before downloading.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeedManifest {
    #[serde(default)]
    min_shell_version: Option<String>,
}

/// The versions the feed lists for the package; none when it is not
/// published there (404).
pub(crate) fn fetch(updater: &Updater) -> Result<Vec<FeedVersion>, String> {
    let feed = updater.feed_url()?;
    let url = format!("{}/api/pkg/{}/versions", updater.feed, updater.package);
    let mut response = match agent(&feed).get(&url).call() {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(404)) => return Ok(Vec::new()),
        Err(e) => return Err(format!("GET {url}: {e}")),
    };
    let response: VersionsResponse = response
        .body_mut()
        .with_config()
        .limit(MAX_LISTING_BYTES)
        .read_json()
        .map_err(|e| format!("GET {url}: {e}"))?;
    Ok(response.versions)
}

/// What one check found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// The version installed and activated, if any.
    pub installed: Option<String>,
    /// The newest version above everything else, if `versions.shell` cannot
    /// run it: (version, minShellVersion).
    pub blocked: Option<(Version, Version)>,
    /// The active version was yanked: (version, the one served instead).
    pub yanked: Option<(String, String)>,
}

impl Outcome {
    /// The status a check without a shell update reports.
    pub fn status(&self) -> Status {
        match (&self.installed, &self.yanked, &self.blocked) {
            (Some(version), _, _) => Status::Ready {
                version: version.clone(),
            },
            (None, Some((version, fallback)), _) => Status::Yanked {
                version: version.clone(),
                fallback: fallback.clone(),
            },
            (None, None, Some((version, min))) => Status::NeedsShell {
                version: version.to_string(),
                min_shell_version: min.to_string(),
            },
            (None, None, None) => Status::UpToDate,
        }
    }
}

/// What a check leaves out besides older versions.
#[derive(Debug, Clone, Default)]
pub(crate) struct Skip {
    /// Versions marked bad on this machine.
    pub bad: Vec<String>,
    /// This installation's rollout bucket.
    pub bucket: u8,
}

impl Skip {
    /// The bad versions and the rollout bucket of the installation whose
    /// packages live in `base`.
    pub fn read(base: &Path) -> Self {
        Self {
            bad: frontend::bad_versions(base),
            bucket: base.parent().map_or(0, rollout::bucket),
        }
    }
}

/// Install the newest of `entries` that `versions.shell` can run, if it is
/// newer than the running and the embedded frontend, and activate it.
/// First, if the active version is yanked, roll it back. `versions` may
/// name a shell that is installed but not yet running.
pub(crate) fn apply(
    updater: &Updater,
    versions: &Versions,
    running: &str,
    entries: &[FeedVersion],
    on_download: impl FnOnce(&str),
) -> Result<Outcome, String> {
    let base = updater
        .frontends
        .base
        .as_deref()
        .ok_or("no data directory")?;
    let frontends = Frontends {
        versions: versions.clone(),
        ..updater.frontends.clone()
    };
    let mut outcome = Outcome {
        yanked: withdraw(&frontends, base, entries)?,
        ..Outcome::default()
    };
    let floor = floor(versions, running)?;
    let offer = newest(entries, &floor, &versions.shell, &Skip::read(base));
    outcome.blocked = offer.blocked;
    let Some((version, entry)) = offer.install else {
        return Ok(outcome);
    };
    match install_newest(
        updater,
        &frontends,
        base,
        running,
        &version.to_string(),
        entry,
        on_download,
    ) {
        Ok(installed) => outcome.installed = Some(installed),
        // The rollback happened and needs a restart; that is the news.
        Err(error) if outcome.yanked.is_some() => {
            log::warn!("frontend update failed: {error}");
        }
        Err(error) => return Err(error),
    }
    Ok(outcome)
}

/// Download (unless installed), install, activate and prune `version`.
fn install_newest(
    updater: &Updater,
    frontends: &Frontends,
    base: &Path,
    running: &str,
    version: &str,
    entry: &FeedVersion,
    on_download: impl FnOnce(&str),
) -> Result<String, String> {
    let version = version.to_owned();
    let target = base.join(&version);
    let archive = if frontends.accept(&target).is_ok() {
        None
    } else {
        if updater.keys.is_empty() && !updater.unsigned {
            return Err("no public key to verify packages with (Updater::trust)".into());
        }
        on_download(&version);
        Some(download(updater, entry, &version)?)
    };
    let _lock = disk::lock(base)?;
    clean(base);
    if let Some(archive) = archive {
        install(frontends, base, &version, updater.name(), &archive)?;
    }
    let previous = activate(base, &version)?;
    // The running UI still reads its files; keep them.
    let mut keep = vec![version.as_str(), running];
    keep.extend(previous.as_deref());
    prune(base, &keep, updater.keep_inactive);
    Ok(version)
}

/// If the active version is yanked on the feed, mark it bad and activate
/// the one before it, or none. Returns (yanked, served instead).
#[cfg(feature = "shell")]
pub(crate) fn withdraw_yanked(
    updater: &Updater,
    versions: &Versions,
    entries: &[FeedVersion],
) -> Result<Option<(String, String)>, String> {
    let Some(base) = updater.frontends.base.as_deref() else {
        return Ok(None);
    };
    let frontends = Frontends {
        versions: versions.clone(),
        ..updater.frontends.clone()
    };
    withdraw(&frontends, base, entries)
}

fn withdraw(
    frontends: &Frontends,
    base: &Path,
    entries: &[FeedVersion],
) -> Result<Option<(String, String)>, String> {
    let yanked = |version: &str| entries.iter().any(|e| e.yanked && e.version == version);
    if !frontend::read_active(base).is_some_and(|active| yanked(&active.version)) {
        return Ok(None);
    }
    let _lock = disk::lock(base)?;
    let Some(active) = frontend::read_active(base).filter(|a| yanked(&a.version)) else {
        return Ok(None);
    };
    let mut bad = frontend::bad_versions(base);
    bad.extend(
        entries
            .iter()
            .filter(|e| e.yanked)
            .map(|e| e.version.clone()),
    );
    frontends.roll_back(base, &active, &bad);
    let fallback = frontend::read_active(base).map_or_else(
        || frontends.versions.embedded_frontend.to_string(),
        |a| a.version,
    );
    log::warn!(
        "frontend {} was yanked; {fallback} is served from the next start",
        active.version
    );
    Ok(Some((active.version, fallback)))
}

/// A package must be newer than both the running and the embedded
/// frontend.
pub(crate) fn floor(versions: &Versions, running: &str) -> Result<Version, String> {
    let running = Version::parse(running).map_err(|e| format!("running version: {e}"))?;
    Ok(running.max(versions.embedded_frontend.clone()))
}

/// An HTTP client: 15 s to connect, 5 min in all, and no plain HTTP once
/// the feed is HTTPS (redirects included).
fn agent(feed: &Url) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(300)))
        .https_only(feed.scheme() == "https")
        .build()
        .into()
}

/// What the feed offers above a floor.
#[derive(Debug)]
pub(crate) struct Offer<'a> {
    /// The newest version the shell can run.
    pub install: Option<(Version, &'a FeedVersion)>,
    /// The newest version above `install` that the shell cannot run, with
    /// its `minShellVersion`.
    pub blocked: Option<(Version, Version)>,
}

impl Offer<'_> {
    /// The newest version on offer, runnable or not.
    #[cfg(any(test, feature = "shell"))]
    pub fn newest(&self) -> Option<&Version> {
        match (&self.install, &self.blocked) {
            (_, Some((blocked, _))) => Some(blocked),
            (Some((version, _)), None) => Some(version),
            (None, None) => None,
        }
    }
}

/// The newest stable versions above `floor` that are neither yanked, nor
/// marked bad, nor held back by their rollout: the newest that `shell` can
/// run, judged by the feed's `manifest.minShellVersion` so that a package
/// this shell cannot run is never downloaded, and the newest one above it
/// that `shell` cannot run. An entry without `minShellVersion` is runnable;
/// the archive's own manifest is checked again after download. An entry
/// whose `minShellVersion` is not semver is ignored.
pub(crate) fn newest<'a>(
    entries: &'a [FeedVersion],
    floor: &Version,
    shell: &Version,
    skip: &Skip,
) -> Offer<'a> {
    let mut install: Option<(Version, &FeedVersion)> = None;
    let mut blocked: Option<(Version, Version)> = None;
    let candidates = entries
        .iter()
        .filter(|e| e.channel.as_deref().is_none_or(|c| c == "stable"))
        .filter(|e| !e.yanked && !skip.bad.contains(&e.version))
        .filter(|e| rollout::includes(skip.bucket, e.rollout))
        .filter_map(|e| Version::parse(&e.version).ok().map(|v| (v, e)))
        .filter(|(v, _)| v.pre.is_empty() && v > floor);
    for (version, entry) in candidates {
        let min = entry
            .manifest
            .as_ref()
            .and_then(|m| m.min_shell_version.as_deref());
        match min.map(Version::parse) {
            None => {}
            Some(Ok(min)) if &min <= shell => {}
            Some(Ok(min)) => {
                if blocked.as_ref().is_none_or(|(b, _)| &version > b) {
                    blocked = Some((version, min));
                }
                continue;
            }
            Some(Err(_)) => continue,
        }
        if install.as_ref().is_none_or(|(i, _)| &version > i) {
            install = Some((version, entry));
        }
    }
    if let (Some((version, _)), Some((b, _))) = (&install, &blocked)
        && b <= version
    {
        blocked = None;
    }
    Offer { install, blocked }
}

/// Download the archive and verify its size, SHA-256 and signature.
fn download(updater: &Updater, entry: &FeedVersion, version: &str) -> Result<Vec<u8>, String> {
    let expected = entry
        .checksum
        .as_deref()
        .map(|c| c.strip_prefix("sha256:").unwrap_or(c).to_ascii_lowercase())
        .ok_or("feed entry has no checksum")?;
    if let Some(size) = entry.archive_size
        && size > MAX_ARCHIVE_BYTES
    {
        return Err(format!("archive too large: {size} bytes"));
    }
    let feed = updater.feed_url()?;
    let url = download_url(updater, &feed, &entry.download_url)?;
    let mut bytes = Vec::new();
    agent(&feed)
        .get(url.as_str())
        .call()
        .map_err(|e| format!("GET {url}: {e}"))?
        .into_body()
        .into_reader()
        .take(MAX_ARCHIVE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("GET {url}: {e}"))?;
    if bytes.len() as u64 > MAX_ARCHIVE_BYTES {
        return Err("archive too large".into());
    }
    let actual = hex(&Sha256::digest(&bytes));
    if actual != expected {
        return Err(format!(
            "checksum mismatch: expected {expected}, got {actual}"
        ));
    }
    if !updater.keys.is_empty() {
        let signature = entry
            .signature
            .as_deref()
            .ok_or_else(|| format!("{} {version} is not signed", updater.package))?;
        signature::verify(&updater.keys, signature, &bytes, &updater.package, version)?;
    }
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// `download_url` as an absolute URL: as given, or relative to the feed.
fn absolute(feed: &str, download_url: &str) -> String {
    if download_url.starts_with("http://") || download_url.starts_with("https://") {
        download_url.to_owned()
    } else {
        format!("{feed}/{}", download_url.trim_start_matches('/'))
    }
}

/// The URL to download from, if it is secure and on an allowed origin.
fn download_url(updater: &Updater, feed: &Url, download_url: &str) -> Result<Url, String> {
    let text = absolute(&updater.feed, download_url);
    let url = Url::parse(&text).map_err(|e| format!("download URL {text}: {e}"))?;
    net::require_secure(&url)?;
    let origin = url.origin().ascii_serialization();
    if origin != feed.origin().ascii_serialization() && !updater.origins.contains(&origin) {
        return Err(format!("download URL {url} is not on the feed's origin"));
    }
    Ok(url)
}

/// Remove what an interrupted installation left; the caller holds the
/// lock.
fn clean(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".tmp-") {
            let _ = fs::remove_dir_all(entry.path());
        } else if name.starts_with(".write-") || name.starts_with(".active-") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Extract into a temporary directory, accept it, then move it to
/// `base/<version>`; the caller holds the lock.
fn install(
    frontends: &Frontends,
    base: &Path,
    version: &str,
    name: &str,
    archive: &[u8],
) -> Result<(), String> {
    fs::create_dir_all(base).map_err(|e| format!("{}: {e}", base.display()))?;
    let tmp = base.join(format!(".tmp-{version}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let result = (|| {
        extract(archive, &tmp)?;
        let manifest = frontends.accept(&tmp)?;
        if manifest.name != name {
            return Err(format!(
                "archive contains package {}, expected {name}",
                manifest.name
            ));
        }
        if manifest.version != version {
            return Err(format!(
                "archive contains version {}, feed says {version}",
                manifest.version
            ));
        }
        disk::sync_tree(&tmp)?;
        let target = base.join(version);
        let _ = fs::remove_dir_all(&target);
        fs::rename(&tmp, &target).map_err(|e| format!("{}: {e}", target.display()))?;
        disk::sync_dir(base);
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

/// Unpack regular files and directories only; links, anything that would
/// land outside `dest` and archives beyond the limits are refused.
fn extract(archive: &[u8], dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let mut total: u64 = 0;
    for (count, entry) in tar
        .entries()
        .map_err(|e| format!("archive: {e}"))?
        .enumerate()
    {
        if count >= MAX_ENTRIES {
            return Err(format!("archive has more than {MAX_ENTRIES} entries"));
        }
        let mut entry = entry.map_err(|e| format!("archive: {e}"))?;
        let path: PathBuf = entry
            .path()
            .map_err(|e| format!("archive: {e}"))?
            .into_owned();
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            return Err(format!(
                "archive entry {:?} is not a file or directory",
                path.display().to_string()
            ));
        }
        if path.as_os_str().len() > MAX_PATH_BYTES {
            return Err(format!(
                "archive entry path longer than {MAX_PATH_BYTES} bytes"
            ));
        }
        let depth = path
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count();
        if depth > MAX_DEPTH {
            return Err(format!("archive entry deeper than {MAX_DEPTH} directories"));
        }
        total += entry.size();
        if total > MAX_ARCHIVE_BYTES {
            return Err("archive expands beyond the size limit".into());
        }
        // unpack_in refuses paths that escape `dest` and returns false.
        if !entry.unpack_in(dest).map_err(|e| format!("archive: {e}"))? {
            return Err("archive entry outside the target directory".into());
        }
    }
    Ok(())
}

/// Make `version` active from the next start, on probation, remembering
/// the confirmed version it replaces; the caller holds the lock. Returns
/// that version. Leaves `active.json` alone if it already names `version`.
fn activate(base: &Path, version: &str) -> Result<Option<String>, String> {
    let current = frontend::read_active(base);
    if let Some(current) = current.as_ref().filter(|a| a.version == version) {
        return Ok(current.previous.clone());
    }
    let previous = current.and_then(|a| {
        if a.confirmed {
            Some(a.version)
        } else {
            a.previous
        }
    });
    frontend::write_active(
        base,
        &Active {
            version: version.to_owned(),
            confirmed: false,
            starts: 0,
            previous: previous.clone(),
        },
    )?;
    Ok(previous)
}

/// Remove installed versions except `keep` and the newest `inactive`
/// others; the caller holds the lock. Errors are ignored.
fn prune(base: &Path, keep: &[&str], inactive: usize) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let mut installed: Vec<(Version, PathBuf)> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            (!keep.contains(&name.as_str()))
                .then(|| Version::parse(&name).ok())
                .flatten()
                .map(|v| (v, e.path()))
        })
        .collect();
    installed.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in installed.into_iter().skip(inactive) {
        let _ = fs::remove_dir_all(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::temp_dir;

    fn entry(version: &str, channel: Option<&str>) -> FeedVersion {
        FeedVersion {
            version: version.into(),
            channel: channel.map(Into::into),
            checksum: None,
            archive_size: None,
            signature: None,
            yanked: false,
            rollout: None,
            download_url: String::new(),
            manifest: None,
        }
    }

    fn needs_shell(mut e: FeedVersion, min: &str) -> FeedVersion {
        e.manifest = Some(FeedManifest {
            min_shell_version: Some(min.into()),
        });
        e
    }

    #[test]
    fn download_url_relative_to_the_feed() {
        let feed = "https://feed.example";
        assert_eq!(
            absolute(feed, "/dl/a.tar.gz"),
            "https://feed.example/dl/a.tar.gz"
        );
        assert_eq!(
            absolute(feed, "dl/a.tar.gz"),
            "https://feed.example/dl/a.tar.gz"
        );
        assert_eq!(
            absolute(feed, "https://cdn.example/a.tar.gz"),
            "https://cdn.example/a.tar.gz"
        );
    }

    #[test]
    fn newest_picks_highest_stable_above_floor() {
        let entries = [
            entry("0.2.0", Some("stable")),
            entry("0.10.0", None),
            entry("0.11.0", Some("beta")),
            entry("1.0.0-rc.1", None),
            entry("junk", None),
        ];
        let shell = Version::parse("1.0.0").unwrap();
        let floor = Version::parse("0.1.0").unwrap();
        let offer = newest(&entries, &floor, &shell, &Skip::default());
        assert_eq!(offer.install.unwrap().0.to_string(), "0.10.0");
        assert!(offer.blocked.is_none());
        let floor = Version::parse("0.10.0").unwrap();
        assert!(
            newest(&entries, &floor, &shell, &Skip::default())
                .newest()
                .is_none()
        );
    }

    #[test]
    fn newest_skips_versions_that_need_a_newer_shell() {
        let entries = [
            needs_shell(entry("0.5.0", None), "0.3.0"),
            needs_shell(entry("0.4.0", None), "0.3.0"),
            needs_shell(entry("0.3.0", None), "0.2.0"),
            needs_shell(entry("0.9.0", None), "not-a-version"),
        ];
        let floor = Version::parse("0.1.0").unwrap();
        let old_shell = Version::parse("0.2.3").unwrap();
        let offer = newest(&entries, &floor, &old_shell, &Skip::default());
        assert_eq!(offer.install.as_ref().unwrap().0.to_string(), "0.3.0");
        let (blocked, min) = offer.blocked.clone().unwrap();
        assert_eq!(
            (blocked.to_string(), min.to_string()),
            ("0.5.0".into(), "0.3.0".into())
        );
        assert_eq!(offer.newest().unwrap().to_string(), "0.5.0");
        let new_shell = Version::parse("0.3.0").unwrap();
        let offer = newest(&entries, &floor, &new_shell, &Skip::default());
        assert_eq!(offer.install.unwrap().0.to_string(), "0.5.0");
        assert!(offer.blocked.is_none());
    }

    #[test]
    fn only_blocked_versions_on_offer() {
        let entries = [needs_shell(entry("0.6.0", None), "0.4.0")];
        let floor = Version::parse("0.5.0").unwrap();
        let shell = Version::parse("0.3.0").unwrap();
        let offer = newest(&entries, &floor, &shell, &Skip::default());
        assert!(offer.install.is_none());
        let outcome = Outcome {
            blocked: offer.blocked,
            ..Outcome::default()
        };
        assert_eq!(
            serde_json::to_string(&outcome.status()).unwrap(),
            r#"{"state":"needs-shell","version":"0.6.0","minShellVersion":"0.4.0"}"#
        );
    }

    type Gz = tar::Builder<flate2::write::GzEncoder<Vec<u8>>>;

    fn targz(build: impl FnOnce(&mut Gz)) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        build(&mut builder);
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn file(b: &mut Gz, path: &str, data: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        // set_path refuses "..", so write the raw name to test escapes.
        let name = path.as_bytes();
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.set_cksum();
        b.append(&header, data).unwrap();
    }

    fn frontends(base: &Path) -> Frontends {
        Frontends {
            base: Some(base.to_owned()),
            versions: Versions::parse("0.2.0", "0.1.0").unwrap(),
            required: Vec::new(),
        }
    }

    #[test]
    fn install_and_activate_valid_package() {
        let base = temp_dir("install");
        let archive = targz(|b| {
            file(
                b,
                "./manifest.json",
                br#"{"name":"frontend","version":"0.2.0","minShellVersion":"0.1.0"}"#,
            );
            file(b, "./index.html", b"<html></html>");
        });
        install(&frontends(&base), &base, "0.2.0", "frontend", &archive).unwrap();
        assert_eq!(activate(&base, "0.2.0").unwrap(), None);
        assert!(base.join("0.2.0/index.html").is_file());
        let active = fs::read_to_string(base.join("active.json")).unwrap();
        assert_eq!(
            active,
            r#"{"version":"0.2.0","confirmed":false,"starts":0}"#
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn install_rejects_bad_packages() {
        let base = temp_dir("reject");
        let f = frontends(&base);
        let escape = targz(|b| file(b, "../evil.txt", b"x"));
        assert!(install(&f, &base, "0.2.0", "frontend", &escape).is_err());
        assert!(!base.parent().unwrap().join("evil.txt").exists());

        let wrong_version = targz(|b| {
            file(
                b,
                "manifest.json",
                br#"{"name":"frontend","version":"0.3.0"}"#,
            );
            file(b, "index.html", b"x");
        });
        let err = install(&f, &base, "0.2.0", "frontend", &wrong_version).unwrap_err();
        assert!(err.contains("feed says 0.2.0"), "{err}");

        let needs_newer_shell = targz(|b| {
            file(
                b,
                "manifest.json",
                br#"{"name":"frontend","version":"0.2.0","minShellVersion":"1.0.0"}"#,
            );
            file(b, "index.html", b"x");
        });
        assert!(
            install(&f, &base, "0.2.0", "frontend", &needs_newer_shell)
                .unwrap_err()
                .contains("needs shell")
        );

        let missing_page = targz(|b| {
            file(
                b,
                "manifest.json",
                br#"{"name":"frontend","version":"0.2.0"}"#,
            );
            file(b, "index.html", b"x");
        });
        let strict = frontends(&base).require(["pages/setup/index.html"]);
        assert!(
            install(&strict, &base, "0.2.0", "frontend", &missing_page)
                .unwrap_err()
                .contains("pages/setup/index.html missing")
        );

        assert!(!base.join("0.2.0").exists());
        assert!(!base.join("active.json").exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn prune_keeps_active_running_and_newest_others() {
        let base = temp_dir("prune");
        for v in ["0.1.0", "0.2.0", "0.3.0", "0.4.0", "0.5.0", "0.6.0"] {
            fs::create_dir_all(base.join(v)).unwrap();
        }
        prune(&base, &["0.6.0", "0.2.0"], 2);
        let mut left: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["0.2.0", "0.4.0", "0.5.0", "0.6.0"]);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn status_serializes_as_the_ui_reads_it() {
        let json = serde_json::to_string(&Status::Ready {
            version: "0.2.0".into(),
        })
        .unwrap();
        assert_eq!(json, r#"{"state":"ready","version":"0.2.0"}"#);
        let json = serde_json::to_string(&Status::UpToDate).unwrap();
        assert_eq!(json, r#"{"state":"up-to-date"}"#);
    }

    #[test]
    fn newest_leaves_out_yanked_bad_and_held_back_versions() {
        let mut yanked = entry("0.5.0", None);
        yanked.yanked = true;
        let mut held_back = entry("0.4.0", None);
        held_back.rollout = Some(10);
        let entries = [
            yanked,
            held_back,
            entry("0.3.0", None),
            entry("0.2.0", None),
        ];
        let floor = Version::parse("0.1.0").unwrap();
        let shell = Version::parse("1.0.0").unwrap();
        let skip = Skip {
            bad: vec!["0.3.0".into()],
            bucket: 50,
        };
        let offer = newest(&entries, &floor, &shell, &skip);
        assert_eq!(offer.install.unwrap().0.to_string(), "0.2.0");
        let early = Skip {
            bad: Vec::new(),
            bucket: 9,
        };
        let offer = newest(&entries, &floor, &shell, &early);
        assert_eq!(offer.install.unwrap().0.to_string(), "0.4.0");
    }

    #[test]
    fn install_rejects_another_package() {
        let base = temp_dir("identity");
        let other = targz(|b| {
            file(b, "manifest.json", br#"{"name":"other","version":"0.2.0"}"#);
            file(b, "index.html", b"x");
        });
        let err = install(&frontends(&base), &base, "0.2.0", "frontend", &other).unwrap_err();
        assert!(err.contains("package other"), "{err}");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn extract_limits() {
        let dest = temp_dir("limits");
        let deep = format!("{}f", "d/".repeat(MAX_DEPTH));
        let archive = targz(|b| file(b, &deep, b"x"));
        let err = extract(&archive, &dest.join("deep")).unwrap_err();
        assert!(err.contains("deeper"), "{err}");
        let many = targz(|b| {
            for n in 0..=MAX_ENTRIES {
                file(b, &format!("f{n}"), b"");
            }
        });
        let err = extract(&many, &dest.join("many")).unwrap_err();
        assert!(err.contains("entries"), "{err}");
        fs::remove_dir_all(dest).unwrap();
    }

    #[test]
    fn downloads_stay_on_the_feed_origin() {
        let base = temp_dir("origin");
        let updater = Updater::new("me/frontend", "https://feed.example", frontends(&base));
        let feed = updater.feed_url().unwrap();
        assert!(download_url(&updater, &feed, "/dl/a.tar.gz").is_ok());
        assert!(download_url(&updater, &feed, "https://feed.example:443/a").is_ok());
        assert!(download_url(&updater, &feed, "https://cdn.example/a").is_err());
        assert!(download_url(&updater, &feed, "http://feed.example/a").is_err());
        let updater = updater.allow_origin("https://cdn.example").unwrap();
        assert!(download_url(&updater, &feed, "https://cdn.example/a").is_ok());
        assert!(
            Updater::new("me/frontend", "http://feed.example", frontends(&base))
                .feed_url()
                .is_err()
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn activate_remembers_the_confirmed_version() {
        let base = temp_dir("previous");
        activate(&base, "0.2.0").unwrap();
        // 0.2.0 is unconfirmed: 0.3.0 replaces it without a predecessor.
        assert_eq!(activate(&base, "0.3.0").unwrap(), None);
        let mut active = frontend::read_active(&base).unwrap();
        active.confirmed = true;
        frontend::write_active(&base, &active).unwrap();
        assert_eq!(activate(&base, "0.4.0").unwrap().as_deref(), Some("0.3.0"));
        // 0.4.0 is unconfirmed: 0.5.0 keeps 0.3.0 as the way back.
        assert_eq!(activate(&base, "0.5.0").unwrap().as_deref(), Some("0.3.0"));
        assert_eq!(activate(&base, "0.5.0").unwrap().as_deref(), Some("0.3.0"));
        fs::remove_dir_all(base).unwrap();
    }

    /// A feed on loopback that answers `routes` (path → body) and 404
    /// otherwise, until the test ends.
    fn serve(routes: Vec<(String, Vec<u8>)>) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                let mut stream = reader.into_inner();
                let response = routes.iter().find(|(p, _)| *p == path);
                let (status, body) = match response {
                    Some((_, body)) => ("200 OK", body.clone()),
                    None => ("404 Not Found", Vec::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        format!("http://{address}")
    }

    fn package(version: &str) -> Vec<u8> {
        let manifest = format!(r#"{{"name":"frontend","version":"{version}"}}"#);
        targz(|b| {
            file(b, "manifest.json", manifest.as_bytes());
            file(b, "index.html", version.as_bytes());
        })
    }

    fn feed_entry(version: &str, archive: &[u8], signature: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "version": version,
            "channel": "stable",
            "checksum": format!("sha256:{}", hex(&Sha256::digest(archive))),
            "archive_size": archive.len(),
            "signature": signature,
            "download_url": format!("/dl/{version}.tar.gz"),
        })
    }

    fn feed(entries: &[serde_json::Value], archives: &[(&str, &[u8])]) -> String {
        let mut routes = vec![(
            "/api/pkg/me/frontend/versions".to_owned(),
            serde_json::to_vec(&serde_json::json!({ "versions": entries })).unwrap(),
        )];
        for (version, archive) in archives {
            routes.push((format!("/dl/{version}.tar.gz"), archive.to_vec()));
        }
        serve(routes)
    }

    fn check(updater: &Updater, running: &str) -> Result<Outcome, String> {
        let entries = fetch(updater)?;
        let versions = updater.frontends.versions.clone();
        apply(updater, &versions, running, &entries, |_| {})
    }

    #[test]
    fn signed_packages_only() {
        let root = temp_dir("signed");
        let base = root.join("frontends");
        let (public, sign) = crate::signature::testing::key_pair();
        let v3 = package("0.3.0");
        let good = sign(&v3, "package:me/frontend version:0.3.0");
        let replayed = sign(&v3, "package:me/frontend version:0.2.5");

        let unsigned = feed(&[feed_entry("0.3.0", &v3, None)], &[("0.3.0", &v3)]);
        let updater = Updater::new("me/frontend", &unsigned, frontends(&base));
        let err = check(&updater, "0.1.0").unwrap_err();
        assert!(err.contains("no public key"), "{err}");
        let trusting = updater.clone().trust(&public).unwrap();
        let err = check(&trusting, "0.1.0").unwrap_err();
        assert!(err.contains("not signed"), "{err}");
        let outcome = check(&updater.clone().allow_unsigned(), "0.1.0").unwrap();
        assert_eq!(outcome.installed.as_deref(), Some("0.3.0"));
        fs::remove_dir_all(&base).unwrap();

        let wrong = feed(
            &[feed_entry("0.3.0", &v3, Some(&replayed))],
            &[("0.3.0", &v3)],
        );
        let updater = Updater::new("me/frontend", &wrong, frontends(&base))
            .trust(&public)
            .unwrap();
        let err = check(&updater, "0.1.0").unwrap_err();
        assert!(err.contains("version 0.3.0"), "{err}");
        assert!(!base.join("0.3.0").exists());

        let signed = feed(&[feed_entry("0.3.0", &v3, Some(&good))], &[("0.3.0", &v3)]);
        let updater = Updater::new("me/frontend", &signed, frontends(&base))
            .trust(&public)
            .unwrap();
        let outcome = check(&updater, "0.1.0").unwrap();
        assert_eq!(
            outcome.status(),
            Status::Ready {
                version: "0.3.0".into()
            }
        );
        assert_eq!(
            fs::read_to_string(base.join("0.3.0/index.html")).unwrap(),
            "0.3.0"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn yanked_active_version_rolls_back() {
        let root = temp_dir("yank");
        let base = root.join("frontends");
        let v2 = package("0.2.0");
        let v3 = package("0.3.0");
        let entries = [
            feed_entry("0.2.0", &v2, None),
            feed_entry("0.3.0", &v3, None),
        ];
        let url = feed(&entries, &[("0.2.0", &v2), ("0.3.0", &v3)]);
        let updater = Updater::new("me/frontend", &url, frontends(&base)).allow_unsigned();
        assert_eq!(
            check(&updater, "0.1.0").unwrap().installed.as_deref(),
            Some("0.3.0")
        );
        // 0.3.0 runs and confirms; it was installed straight over the
        // embedded frontend, so there is no way back but the embedded one.
        let mut active = frontend::read_active(&base).unwrap();
        active.confirmed = true;
        frontend::write_active(&base, &active).unwrap();

        let mut yanked = entries.to_vec();
        yanked[1]["yanked"] = serde_json::json!(true);
        // A newer version whose download fails does not hide the rollback.
        yanked.push(feed_entry("0.4.0", &package("0.4.0"), None));
        let url = feed(&yanked, &[("0.2.0", &v2)]);
        let updater = Updater::new("me/frontend", &url, frontends(&base)).allow_unsigned();
        let outcome = check(&updater, "0.3.0").unwrap();
        assert_eq!(
            outcome.status(),
            Status::Yanked {
                version: "0.3.0".into(),
                fallback: "0.1.0".into()
            }
        );
        assert!(frontend::read_active(&base).is_none());
        assert_eq!(frontend::bad_versions(&base), ["0.3.0"]);
        // Never installed again, also when the yank is lifted.
        let url = feed(&entries, &[("0.2.0", &v2), ("0.3.0", &v3)]);
        let updater = Updater::new("me/frontend", &url, frontends(&base)).allow_unsigned();
        assert_eq!(
            check(&updater, "0.1.0").unwrap().installed.as_deref(),
            Some("0.2.0")
        );
        fs::remove_dir_all(root).unwrap();
    }
}
