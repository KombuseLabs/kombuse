//! Which frontend a shell serves, and serving it.
//!
//! A frontend package is a directory with a `manifest.json` and the files a
//! web build produced. Installed packages live under one base directory:
//!
//! ```text
//! <data_dir>/<identifier>/frontends/
//!   active.json        {"version":"0.3.0","confirmed":false,"starts":1,"previous":"0.2.0"}
//!   bad.json           {"versions":["0.2.5"]}
//!   0.3.0/
//!     manifest.json
//!     index.html
//!     assets/…
//!   0.2.0/…
//! ```
//!
//! [`Frontends::select`] picks the active package if it is usable, else the
//! frontend embedded in the shell at build time.
//!
//! A newly installed package is on probation until the UI it serves calls
//! [`Selection::confirm`] (once it has rendered). [`Frontends::select`]
//! counts the starts of an unconfirmed package; at the
//! [`MAX_UNCONFIRMED_STARTS`]+1-th start it marks the package bad and
//! serves the version that was active before it (`previous`), or the
//! embedded frontend. A bad version is never served or installed again.
//!
//! [`install`] puts the chosen
//! one in place of Tauri's asset provider, so the webview keeps its origin
//! and everything that reads assets through Tauri (the default protocol,
//! `AppHandle::asset_resolver`, an app's own scheme built on it) reads the
//! selected frontend.

use std::borrow::Cow;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use semver::Version;
use serde::{Deserialize, Serialize};
use tauri::utils::assets::{AssetKey, AssetsIter, CspHash};
use tauri::{Assets, Context, Runtime};

use crate::disk;

/// Starts an unconfirmed package gets before it is marked bad.
pub const MAX_UNCONFIRMED_STARTS: u32 = 2;

/// The fields a shell reads from a package's `manifest.json`. Other fields
/// (`author`, `type`, `channel`, … for a package feed) are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    /// The package's name.
    pub name: String,
    /// Its version, semver.
    pub version: String,
    /// The document the shell loads first, relative to the package.
    #[serde(default = "default_entry")]
    pub entry: String,
    /// Oldest shell that can run this frontend; absent means any.
    #[serde(default)]
    pub min_shell_version: Option<String>,
}

fn default_entry() -> String {
    "index.html".into()
}

/// The versions a package is checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Versions {
    /// The running shell.
    pub shell: Version,
    /// The frontend compiled into the shell.
    pub embedded_frontend: Version,
}

impl Versions {
    /// Both versions from their text, e.g. `env!("CARGO_PKG_VERSION")` and
    /// the web build's version.
    ///
    /// # Errors
    ///
    /// When either is not semver; the message names which one.
    pub fn parse(shell: &str, embedded_frontend: &str) -> Result<Self, String> {
        Ok(Self {
            shell: Version::parse(shell).map_err(|e| format!("shell version {shell:?}: {e}"))?,
            embedded_frontend: Version::parse(embedded_frontend)
                .map_err(|e| format!("frontend version {embedded_frontend:?}: {e}"))?,
        })
    }
}

/// Which frontend the shell serves. Serialized as
/// `{"source":"embedded","version":…}` or
/// `{"source":"installed","version":…,"path":…}` for the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "source", rename_all = "lowercase")]
pub enum Selection {
    /// The frontend compiled into the shell.
    Embedded {
        /// Its version.
        version: String,
    },
    /// A package from disk.
    Installed {
        /// Its version, from its manifest.
        version: String,
        /// Its directory.
        path: PathBuf,
    },
}

impl Selection {
    /// The version served.
    #[must_use]
    pub fn version(&self) -> &str {
        match self {
            Selection::Embedded { version } | Selection::Installed { version, .. } => version,
        }
    }

    /// Record that the package being served works: the UI came up. Ends
    /// its probation, so later starts never roll it back. Call it once the
    /// first page has rendered (from a command the page invokes). Does
    /// nothing for the embedded frontend, a testing override or a package
    /// already confirmed; returns whether it confirmed one.
    ///
    /// Waits while another thread or instance installs a package, so call
    /// it off the main thread (an `async` command does).
    ///
    /// # Errors
    ///
    /// When `active.json` cannot be locked or written.
    pub fn confirm(&self) -> Result<bool, String> {
        let Selection::Installed { version, path } = self else {
            return Ok(false);
        };
        let Some(base) = path.parent() else {
            return Ok(false);
        };
        if !base.join("active.json").is_file() {
            return Ok(false);
        }
        let _lock = disk::lock(base)?;
        let Some(mut active) = read_active(base) else {
            return Ok(false);
        };
        if active.confirmed || active.version != *version || base.join(&active.version) != *path {
            return Ok(false);
        }
        active.confirmed = true;
        active.starts = 0;
        write_active(base, &active)?;
        Ok(true)
    }
}

/// Where installed frontends live and what makes one usable.
#[derive(Debug, Clone)]
pub struct Frontends {
    /// The directory of installed packages and `active.json`; `None` when
    /// the platform has no data directory.
    pub base: Option<PathBuf>,
    /// The versions a package is checked against.
    pub versions: Versions,
    /// Files every package must hold besides its entry, relative to it
    /// (e.g. one document per window kind).
    pub required: Vec<String>,
}

impl Frontends {
    /// Packages under `<data_dir>/<identifier>/frontends`, the base Tauri's
    /// `app_data_dir()` uses, resolved without an `AppHandle` so that it is
    /// known before the first window asks for an asset.
    #[must_use]
    pub fn new(identifier: &str, versions: Versions) -> Self {
        Self {
            base: dirs::data_dir().map(|dir| dir.join(identifier).join("frontends")),
            versions,
            required: Vec::new(),
        }
    }

    /// Also require `files` in every package.
    #[must_use]
    pub fn require<S: Into<String>>(mut self, files: impl IntoIterator<Item = S>) -> Self {
        self.required.extend(files.into_iter().map(Into::into));
        self
    }

    /// The frontend to serve: `override_dir` if given (a testing override),
    /// else the version `active.json` names, subject to its probation (see
    /// the module documentation). A candidate that [`accept`] refuses falls
    /// back to the previously active package, then to the embedded
    /// frontend; the reason is logged.
    ///
    /// Writes `active.json` and `bad.json` only when no other instance
    /// holds the lock on the directory.
    ///
    /// [`accept`]: Frontends::accept
    #[must_use]
    pub fn select(&self, override_dir: Option<PathBuf>) -> Selection {
        let embedded = Selection::Embedded {
            version: self.versions.embedded_frontend.to_string(),
        };
        if let Some(dir) = override_dir {
            return self.serve(dir).unwrap_or(embedded);
        }
        let Some(base) = self.base.as_deref() else {
            return embedded;
        };
        let Some(mut active) = read_active(base) else {
            return embedded;
        };
        let lock = disk::try_lock(base);
        let bad = bad_versions(base);
        let refused = if bad.contains(&active.version) {
            "it is marked bad".to_owned()
        } else if !active.confirmed && active.starts >= MAX_UNCONFIRMED_STARTS {
            let reason = format!("its UI did not confirm in {} starts", active.starts);
            if lock.is_some() {
                self.roll_back(base, &active, &bad);
            }
            reason
        } else {
            let dir = base.join(&active.version);
            match self.accept(&dir) {
                Ok(manifest) => {
                    if !active.confirmed && lock.is_some() {
                        active.starts += 1;
                        if let Err(error) = write_active(base, &active) {
                            log::warn!("{error}");
                        }
                    }
                    return Selection::Installed {
                        version: manifest.version,
                        path: dir,
                    };
                }
                Err(reason) => reason,
            }
        };
        log::warn!("frontend {} not used: {refused}", active.version);
        active
            .previous
            .as_deref()
            .filter(|previous| is_plain_name(previous) && !bad.iter().any(|b| b == previous))
            .and_then(|previous| self.serve(base.join(previous)))
            .unwrap_or_else(|| {
                log::warn!(
                    "using embedded frontend {}",
                    self.versions.embedded_frontend
                );
                embedded
            })
    }

    /// The package in `dir` as a selection, if [`accept`] accepts it.
    ///
    /// [`accept`]: Frontends::accept
    fn serve(&self, dir: PathBuf) -> Option<Selection> {
        match self.accept(&dir) {
            Ok(manifest) => Some(Selection::Installed {
                version: manifest.version,
                path: dir,
            }),
            Err(reason) => {
                log::warn!("frontend at {} not used ({reason})", dir.display());
                None
            }
        }
    }

    /// Mark `active` bad and make its predecessor active, or none.
    pub(crate) fn roll_back(&self, base: &Path, active: &Active, bad: &[String]) {
        if let Err(error) = mark_bad(base, &active.version) {
            log::warn!("{error}");
        }
        let previous = active
            .previous
            .clone()
            .filter(|p| is_plain_name(p) && !bad.contains(p))
            .filter(|p| self.accept(&base.join(p)).is_ok());
        let result = match previous {
            Some(version) => write_active(
                base,
                &Active {
                    version,
                    confirmed: true,
                    starts: 0,
                    previous: None,
                },
            ),
            None => remove_active(base),
        };
        if let Err(error) = result {
            log::warn!("{error}");
        }
    }

    /// The package in `dir` if it may be served: [`read`] accepts it, every
    /// required file is there and [`check`] accepts its versions.
    ///
    /// # Errors
    ///
    /// Why the package may not be served, as a message for a log.
    pub fn accept(&self, dir: &Path) -> Result<Manifest, String> {
        let manifest = read(dir)?;
        for file in &self.required {
            let relative = safe_relative(file)
                .ok_or_else(|| format!("required file {file:?} is not a relative path"))?;
            if !dir.join(relative).is_file() {
                return Err(format!("required file {file} missing"));
            }
        }
        check(manifest, &self.versions)
    }
}

/// The manifest of the package in `dir`, if it is readable and its entry
/// file exists.
///
/// # Errors
///
/// When `manifest.json` is missing or invalid, or its entry is not a
/// relative path to an existing file.
pub fn read(dir: &Path) -> Result<Manifest, String> {
    let text = fs::read_to_string(dir.join("manifest.json"))
        .map_err(|err| format!("manifest.json: {err}"))?;
    let manifest: Manifest =
        serde_json::from_str(&text).map_err(|err| format!("manifest.json: {err}"))?;
    let entry = safe_relative(&manifest.entry).ok_or("manifest entry is not a relative path")?;
    if !dir.join(entry).is_file() {
        return Err(format!("entry {} missing", manifest.entry));
    }
    Ok(manifest)
}

/// The version rules for a package:
/// - its `version` is semver,
/// - its `minShellVersion`, if any, is not newer than the shell,
/// - it is not older than the embedded frontend (a shell update that ships
///   a newer frontend wins over an older download).
///
/// # Errors
///
/// The first rule the package breaks.
pub fn check(manifest: Manifest, versions: &Versions) -> Result<Manifest, String> {
    let version = Version::parse(&manifest.version)
        .map_err(|err| format!("version {:?}: {err}", manifest.version))?;
    if let Some(min) = &manifest.min_shell_version {
        let min = Version::parse(min).map_err(|err| format!("minShellVersion {min:?}: {err}"))?;
        if versions.shell < min {
            return Err(format!(
                "needs shell >= {min}, this shell is {}",
                versions.shell
            ));
        }
    }
    if version < versions.embedded_frontend {
        return Err(format!(
            "version {version} is older than the embedded frontend"
        ));
    }
    Ok(manifest)
}

/// `active.json`: the package served from the next start and its
/// probation. A file without `confirmed` (written by 0.2) counts as
/// confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Active {
    /// The version, a directory next to the file.
    pub version: String,
    /// Its UI came up ([`Selection::confirm`]).
    #[serde(default = "confirmed_default")]
    pub confirmed: bool,
    /// Starts without a confirmation.
    #[serde(default)]
    pub starts: u32,
    /// The confirmed version it replaced, for a rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
}

fn confirmed_default() -> bool {
    true
}

/// `base/active.json`, if it names a plain version.
pub(crate) fn read_active(base: &Path) -> Option<Active> {
    let text = fs::read_to_string(base.join("active.json")).ok()?;
    match serde_json::from_str::<Active>(&text) {
        Ok(active) if is_plain_name(&active.version) => Some(active),
        Ok(active) => {
            log::warn!(
                "ignoring active.json with invalid version {:?}",
                active.version
            );
            None
        }
        Err(err) => {
            log::warn!("ignoring unreadable active.json: {err}");
            None
        }
    }
}

/// The directory `base/active.json` names, if it names a plain version.
#[cfg(test)]
pub(crate) fn active_dir(base: &Path) -> Option<PathBuf> {
    read_active(base).map(|active| base.join(active.version))
}

/// Replace `base/active.json`; the caller holds the lock.
pub(crate) fn write_active(base: &Path, active: &Active) -> Result<(), String> {
    let body = serde_json::to_vec(active).map_err(|e| e.to_string())?;
    disk::write_atomic(&base.join("active.json"), &body)
}

/// Serve the embedded frontend from the next start; the caller holds the
/// lock.
pub(crate) fn remove_active(base: &Path) -> Result<(), String> {
    let path = base.join("active.json");
    match fs::remove_file(&path) {
        Ok(()) => {
            disk::sync_dir(base);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Bad {
    versions: Vec<String>,
}

/// The versions marked bad in `base/bad.json`.
pub(crate) fn bad_versions(base: &Path) -> Vec<String> {
    fs::read_to_string(base.join("bad.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Bad>(&text).ok())
        .map(|bad| bad.versions)
        .unwrap_or_default()
}

/// Add `version` to `base/bad.json`; the caller holds the lock.
pub(crate) fn mark_bad(base: &Path, version: &str) -> Result<(), String> {
    let mut bad = Bad {
        versions: bad_versions(base),
    };
    if bad.versions.iter().any(|v| v == version) {
        return Ok(());
    }
    bad.versions.push(version.to_owned());
    let body = serde_json::to_vec(&bad).map_err(|e| e.to_string())?;
    disk::write_atomic(&base.join("bad.json"), &body)
}

/// A single path segment such as `0.2.0`, never `..` or a path.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

/// An asset key (`/assets/index.js`) as a relative path that cannot leave
/// the package directory.
pub(crate) fn safe_relative(key: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in Path::new(key.trim_start_matches('/')).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// The files of an installed package, listed once.
#[derive(Debug)]
struct Dir {
    root: PathBuf,
    /// Asset keys (`/index.html`, `/assets/a.js`), sorted.
    keys: Vec<String>,
}

impl Dir {
    fn open(root: PathBuf) -> Self {
        let mut keys = Vec::new();
        list(&root, "", &mut keys);
        keys.sort();
        Self { root, keys }
    }

    /// The file `key` names, exactly; no fallback to another document.
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        safe_relative(key).and_then(|relative| fs::read(self.root.join(relative)).ok())
    }
}

/// Regular files under `dir`, as keys below `prefix`. Links are skipped:
/// the installer never creates any.
fn list(dir: &Path, prefix: &str, keys: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let key = format!("{prefix}/{name}");
        if kind.is_dir() {
            list(&entry.path(), &key, keys);
        } else if kind.is_file() {
            keys.push(key);
        }
    }
}

struct Inner<R: Runtime> {
    dir: Option<Dir>,
    embedded: Box<dyn Assets<R>>,
    log_requests: bool,
}

impl<R: Runtime> Inner<R> {
    fn get(&self, key: &str) -> Option<Cow<'_, [u8]>> {
        let Some(dir) = &self.dir else {
            return self.embedded.get(&AssetKey::from(key));
        };
        // No mixing: a file missing from the package is missing, so one UI
        // never loads files of two builds.
        let found = dir.get(key).map(Cow::Owned);
        if self.log_requests {
            let status = if found.is_some() { "hit" } else { "miss" };
            log::info!("asset {status} {key}");
        }
        found
    }
}

/// Tauri's asset provider, answered from the selected package on disk or
/// from the embedded frontend.
pub struct FrontendAssets<R: Runtime>(Arc<Inner<R>>);

/// Exact look-ups in the frontend being served, for an app's own protocol
/// handler. Unlike `AppHandle::asset_resolver`, a missing file is `None`,
/// never `index.html`, and a look-up reads one file, not every file.
pub struct Served<R: Runtime>(Arc<Inner<R>>);

impl<R: Runtime> std::fmt::Debug for Inner<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frontend")
            .field("dir", &self.dir.as_ref().map(|dir| &dir.root))
            .field("log_requests", &self.log_requests)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> std::fmt::Debug for FrontendAssets<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FrontendAssets").field(&self.0).finish()
    }
}

impl<R: Runtime> std::fmt::Debug for Served<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Served").field(&self.0).finish()
    }
}

impl<R: Runtime> Clone for Served<R> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<R: Runtime> Served<R> {
    /// The bytes of `key` (`/index.html`, `assets/a.js`), if the frontend
    /// holds that file.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.0.get(key).map(Cow::into_owned)
    }
}

impl<R: Runtime> FrontendAssets<R> {
    /// Files from the package `selection` names, or `embedded` when it names
    /// the embedded frontend. `log_requests` logs every request served from
    /// disk at info level.
    #[must_use]
    pub fn new(selection: &Selection, embedded: Box<dyn Assets<R>>, log_requests: bool) -> Self {
        let dir = match selection {
            Selection::Embedded { .. } => None,
            Selection::Installed { path, .. } => Some(Dir::open(path.clone())),
        };
        Self(Arc::new(Inner {
            dir,
            embedded,
            log_requests,
        }))
    }

    /// A handle for exact look-ups in the same files.
    #[must_use]
    pub fn served(&self) -> Served<R> {
        Served(Arc::clone(&self.0))
    }
}

impl<R: Runtime> Assets<R> for FrontendAssets<R> {
    fn get(&self, key: &AssetKey) -> Option<Cow<'_, [u8]>> {
        self.0.get(key.as_ref())
    }

    /// Every file of the package; an installed package's files are read as
    /// the iterator reaches them.
    fn iter(&self) -> Box<AssetsIter<'_>> {
        match &self.0.dir {
            None => self.0.embedded.iter(),
            Some(dir) => Box::new(dir.keys.iter().filter_map(|key| {
                dir.get(key)
                    .map(|bytes| (Cow::Borrowed(key.as_str()), Cow::Owned(bytes)))
            })),
        }
    }

    fn csp_hashes(&self, html_path: &AssetKey) -> Box<dyn Iterator<Item = CspHash<'_>> + '_> {
        match &self.0.dir {
            None => self.0.embedded.csp_hashes(html_path),
            // Hashes computed at build time do not match files from disk. A
            // shell that serves packages sets its CSP itself (none, or per
            // response in its own protocol).
            Some(_) => Box::new(std::iter::empty()),
        }
    }
}

/// Serve `selection` in place of the assets `context` was generated with,
/// which stay the fallback. Call before the app is built. Returns a handle
/// for exact look-ups.
pub fn install<R: Runtime>(
    context: &mut Context<R>,
    selection: &Selection,
    log_requests: bool,
) -> Served<R> {
    let embedded = context.set_assets(Box::new(NoAssets));
    let assets = FrontendAssets::new(selection, embedded, log_requests);
    let served = assets.served();
    context.set_assets(Box::new(assets));
    served
}

/// Stands in for a moment while the generated assets move into
/// [`FrontendAssets`].
struct NoAssets;

impl<R: Runtime> Assets<R> for NoAssets {
    fn get(&self, _: &AssetKey) -> Option<Cow<'_, [u8]>> {
        None
    }

    fn iter(&self) -> Box<AssetsIter<'_>> {
        Box::new(std::iter::empty())
    }

    fn csp_hashes(&self, _: &AssetKey) -> Box<dyn Iterator<Item = CspHash<'_>> + '_> {
        Box::new(std::iter::empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::temp_dir;

    #[test]
    fn safe_relative_rejects_escapes() {
        assert_eq!(
            safe_relative("/assets/a.js"),
            Some(PathBuf::from("assets/a.js"))
        );
        assert_eq!(
            safe_relative("index.html"),
            Some(PathBuf::from("index.html"))
        );
        assert_eq!(safe_relative("/../secret"), None);
        assert_eq!(safe_relative("/a/../../b"), None);
        assert_eq!(safe_relative("/"), None);
    }

    #[test]
    fn plain_name() {
        assert!(is_plain_name("0.2.0"));
        assert!(!is_plain_name(".."));
        assert!(!is_plain_name("../x"));
        assert!(!is_plain_name(""));
    }

    fn versions(shell: &str, embedded: &str) -> Versions {
        Versions::parse(shell, embedded).unwrap()
    }

    fn frontends(base: &Path) -> Frontends {
        Frontends {
            base: Some(base.to_owned()),
            versions: versions("0.2.0", "0.1.0"),
            required: Vec::new(),
        }
    }

    #[test]
    fn read_requires_manifest_and_entry() {
        let dir = temp_dir("read");
        assert!(read(&dir).is_err());
        fs::write(
            dir.join("manifest.json"),
            r#"{"name":"f","version":"0.2.0"}"#,
        )
        .unwrap();
        assert!(read(&dir).unwrap_err().contains("entry"));
        fs::write(dir.join("index.html"), "<html></html>").unwrap();
        assert_eq!(read(&dir).unwrap().version, "0.2.0");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn accept_requires_the_required_files() {
        let dir = temp_dir("required");
        fs::write(
            dir.join("manifest.json"),
            r#"{"name":"f","version":"0.2.0"}"#,
        )
        .unwrap();
        fs::write(dir.join("index.html"), "x").unwrap();
        let frontends = frontends(&dir).require(["pages/a/index.html"]);
        assert!(
            frontends
                .accept(&dir)
                .unwrap_err()
                .contains("pages/a/index.html missing")
        );
        fs::create_dir_all(dir.join("pages/a")).unwrap();
        fs::write(dir.join("pages/a/index.html"), "a").unwrap();
        assert!(frontends.accept(&dir).is_ok());
        let escape = super::Frontends {
            required: vec!["../x".into()],
            ..frontends
        };
        assert!(escape.accept(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    fn manifest(version: &str, min_shell: Option<&str>) -> Manifest {
        Manifest {
            name: "frontend".into(),
            version: version.into(),
            entry: default_entry(),
            min_shell_version: min_shell.map(Into::into),
        }
    }

    #[test]
    fn check_version_rules() {
        let v = versions("0.2.0", "0.1.0");
        assert!(check(manifest("0.2.0", None), &v).is_ok());
        assert!(check(manifest("0.1.0", Some("0.2.0")), &v).is_ok());
        assert!(
            check(manifest("0.3.0", Some("0.3.0")), &v)
                .unwrap_err()
                .contains("needs shell")
        );
        assert!(
            check(manifest("0.0.9", None), &v)
                .unwrap_err()
                .contains("older than the embedded")
        );
        assert!(check(manifest("latest", None), &v).is_err());
        assert!(check(manifest("0.2.0", Some("soon")), &v).is_err());
    }

    #[test]
    fn manifest_reads_package_feed_fields() {
        let m: Manifest = serde_json::from_str(
            r#"{"author":"a","name":"frontend","version":"0.2.0","type":"app-update",
                "channel":"stable","schema":1,"minShellVersion":"0.1.0","entry":"index.html"}"#,
        )
        .unwrap();
        assert_eq!(m.min_shell_version.as_deref(), Some("0.1.0"));
    }

    #[test]
    fn active_json_selects_version_dir() {
        let base = temp_dir("active");
        assert_eq!(active_dir(&base), None);
        fs::write(base.join("active.json"), r#"{"version":"../evil"}"#).unwrap();
        assert_eq!(active_dir(&base), None);
        fs::write(base.join("active.json"), r#"{"version":"0.2.0"}"#).unwrap();
        assert_eq!(active_dir(&base), Some(base.join("0.2.0")));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn select_falls_back_to_embedded() {
        let base = temp_dir("select");
        let frontends = frontends(&base);
        let embedded = Selection::Embedded {
            version: "0.1.0".into(),
        };
        assert_eq!(frontends.select(None), embedded);
        fs::write(base.join("active.json"), r#"{"version":"0.2.0"}"#).unwrap();
        assert_eq!(frontends.select(None), embedded, "named but missing");
        let dir = base.join("0.2.0");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"{"name":"f","version":"0.2.0"}"#,
        )
        .unwrap();
        fs::write(dir.join("index.html"), "x").unwrap();
        assert_eq!(
            frontends.select(None),
            Selection::Installed {
                version: "0.2.0".into(),
                path: dir.clone(),
            }
        );
        assert_eq!(frontends.select(Some(base.join("nowhere"))), embedded);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn dir_lists_every_file_and_reads_exactly() {
        let root = temp_dir("dir");
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::create_dir_all(root.join("pages/setup")).unwrap();
        fs::write(root.join("index.html"), "i").unwrap();
        fs::write(root.join("assets/a.js"), "a").unwrap();
        fs::write(root.join("pages/setup/index.html"), "s").unwrap();
        let dir = Dir::open(root.clone());
        assert_eq!(
            dir.keys,
            ["/assets/a.js", "/index.html", "/pages/setup/index.html"]
        );
        assert_eq!(
            dir.get("/pages/setup/index.html").as_deref(),
            Some(&b"s"[..])
        );
        assert_eq!(dir.get("assets/a.js").as_deref(), Some(&b"a"[..]));
        assert_eq!(dir.get("/missing.html"), None);
        assert_eq!(dir.get("/../dir"), None);
        fs::remove_dir_all(root).unwrap();
    }

    fn package(base: &Path, version: &str) -> PathBuf {
        let dir = base.join(version);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            format!(r#"{{"name":"f","version":"{version}"}}"#),
        )
        .unwrap();
        fs::write(dir.join("index.html"), version).unwrap();
        dir
    }

    fn installed(dir: &Path, version: &str) -> Selection {
        Selection::Installed {
            version: version.into(),
            path: dir.to_owned(),
        }
    }

    #[test]
    fn unconfirmed_package_rolls_back_after_its_starts() {
        let base = temp_dir("probation");
        let frontends = frontends(&base);
        let old = package(&base, "0.2.0");
        let new = package(&base, "0.3.0");
        fs::write(
            base.join("active.json"),
            r#"{"version":"0.3.0","confirmed":false,"starts":0,"previous":"0.2.0"}"#,
        )
        .unwrap();
        for start in 1..=MAX_UNCONFIRMED_STARTS {
            assert_eq!(frontends.select(None), installed(&new, "0.3.0"));
            assert_eq!(read_active(&base).unwrap().starts, start);
        }
        assert_eq!(frontends.select(None), installed(&old, "0.2.0"));
        assert_eq!(bad_versions(&base), ["0.3.0"]);
        let active = read_active(&base).unwrap();
        assert_eq!((active.version.as_str(), active.confirmed), ("0.2.0", true));
        assert_eq!(frontends.select(None), installed(&old, "0.2.0"));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn confirmed_package_stays() {
        let base = temp_dir("confirm");
        let frontends = frontends(&base);
        let new = package(&base, "0.3.0");
        fs::write(
            base.join("active.json"),
            r#"{"version":"0.3.0","confirmed":false,"starts":0}"#,
        )
        .unwrap();
        let selection = frontends.select(None);
        assert_eq!(selection.confirm(), Ok(true));
        assert_eq!(selection.confirm(), Ok(false));
        for _ in 0..=MAX_UNCONFIRMED_STARTS {
            assert_eq!(frontends.select(None), installed(&new, "0.3.0"));
        }
        assert!(bad_versions(&base).is_empty());
        let embedded = Selection::Embedded {
            version: "0.1.0".into(),
        };
        assert_eq!(embedded.confirm(), Ok(false));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn rollback_without_predecessor_serves_embedded() {
        let base = temp_dir("embedded-rollback");
        let frontends = frontends(&base);
        package(&base, "0.3.0");
        fs::write(
            base.join("active.json"),
            r#"{"version":"0.3.0","confirmed":false,"starts":2}"#,
        )
        .unwrap();
        let embedded = Selection::Embedded {
            version: "0.1.0".into(),
        };
        assert_eq!(frontends.select(None), embedded);
        assert!(!base.join("active.json").exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn older_active_json_counts_as_confirmed_and_bad_versions_are_skipped() {
        let base = temp_dir("legacy");
        let frontends = frontends(&base);
        let old = package(&base, "0.2.0");
        let new = package(&base, "0.3.0");
        fs::write(base.join("active.json"), r#"{"version":"0.3.0"}"#).unwrap();
        assert!(read_active(&base).unwrap().confirmed);
        for _ in 0..=MAX_UNCONFIRMED_STARTS {
            assert_eq!(frontends.select(None), installed(&new, "0.3.0"));
        }
        fs::write(
            base.join("active.json"),
            r#"{"version":"0.3.0","previous":"0.2.0"}"#,
        )
        .unwrap();
        mark_bad(&base, "0.3.0").unwrap();
        assert_eq!(frontends.select(None), installed(&old, "0.2.0"));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn locked_directory_is_not_written() {
        let base = temp_dir("locked");
        let frontends = frontends(&base);
        let new = package(&base, "0.3.0");
        fs::write(
            base.join("active.json"),
            r#"{"version":"0.3.0","confirmed":false,"starts":0}"#,
        )
        .unwrap();
        let held = disk::lock(&base).unwrap();
        assert_eq!(frontends.select(None), installed(&new, "0.3.0"));
        assert_eq!(read_active(&base).unwrap().starts, 0);
        drop(held);
        fs::remove_dir_all(base).unwrap();
    }
}
