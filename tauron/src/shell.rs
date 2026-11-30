//! Shell self-updates, on top of `tauri-plugin-updater`.
//!
//! The app registers the plugin (`tauri_plugin_updater::Builder`) and
//! configures it as usual: endpoints and the minisign public key in
//! `tauri.conf.json` (`plugins.updater`). The plugin checks the signature;
//! this module adds a [`ShellStatus`] a UI can show, keeps a found update
//! until the app installs it, and reads which frontend a shell release
//! embeds.
//!
//! [`check`] only looks. [`install`] downloads and installs the update
//! [`check`] found, and is the app's call after the user agreed. Nothing
//! here opens a dialog or restarts the app: an installed shell is used
//! from the next start, and the app restarts when it wants.
//!
//! A shell release names the frontend it embeds in its `update.json`, as an
//! extra top-level field the plugin ignores:
//!
//! ```json
//! { "version": "0.4.0", "frontendVersion": "0.6.0", "platforms": { … } }
//! ```
//!
//! `tauron::updates` (features `shell` and `updater`) uses that to coordinate shell and
//! frontend updates.
//!
//! A release may also carry `rollout` (0–100, see the `rollout` module):
//! an installation outside that share sees no update. An endpoint given
//! with [`State::endpoint`] must use HTTPS, or HTTP to this machine.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime, Url};
use tauri_plugin_updater::{Update, UpdaterExt};

/// The event a UI listens to; its payload is a [`ShellStatus`].
pub const EVENT: &str = "shell-update";

/// The `update.json` field that names the frontend a shell release embeds.
pub const FRONTEND_VERSION_FIELD: &str = "frontendVersion";

/// The `update.json` field with the share of installations a release
/// reaches.
pub const ROLLOUT_FIELD: &str = "rollout";

/// Where the shell update stands. Serialized with a `state` tag in kebab
/// case (`{"state":"available","version":"0.4.0","frontendVersion":"0.6.0"}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ShellStatus {
    /// No check has started.
    #[default]
    Idle,
    /// Checks are turned off.
    Disabled,
    /// Asking the update endpoint.
    Checking,
    /// This shell is the newest.
    UpToDate,
    /// The newest release names no build for this system (its target), so
    /// this shell stays as it is: a feed may serve one platform only. Not a
    /// failure, and not "the newest" either.
    NoBuild,
    /// A newer shell is available; [`install`] installs it.
    Available {
        /// Its version.
        version: String,
        /// The frontend it embeds, if its `update.json` says.
        #[serde(rename = "frontendVersion", skip_serializing_if = "Option::is_none")]
        frontend_version: Option<String>,
        /// Its release notes.
        #[serde(skip_serializing_if = "Option::is_none")]
        notes: Option<String>,
    },
    /// Downloading `version`.
    Downloading {
        /// The version being downloaded.
        version: String,
        /// Bytes received so far.
        received: u64,
        /// The size, when the server sent it.
        #[serde(skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
    },
    /// Installed; used from the next start.
    Installed {
        /// The version installed.
        version: String,
    },
    /// The check or the installation failed.
    Failed {
        /// Why.
        error: String,
    },
}

impl ShellStatus {
    /// The status for a found update.
    pub(crate) fn available(update: &Update) -> Self {
        ShellStatus::Available {
            version: update.version.clone(),
            frontend_version: frontend_version(update),
            notes: update.body.clone().filter(|notes| !notes.is_empty()),
        }
    }
}

/// The frontend version a shell release embeds, from its `update.json`.
pub(crate) fn frontend_version(update: &Update) -> Option<String> {
    frontend_version_of(&update.raw_json)
}

fn frontend_version_of(raw_json: &serde_json::Value) -> Option<String> {
    raw_json
        .get(FRONTEND_VERSION_FIELD)
        .and_then(serde_json::Value::as_str)
        .filter(|v| semver::Version::parse(v).is_ok())
        .map(str::to_owned)
}

/// Ask the update endpoint: the plugin's configured one, or `endpoint`.
/// A release whose rollout does not reach this installation counts as no
/// update.
/// What a check found.
pub(crate) enum Found {
    /// A newer shell that reaches this installation.
    Update(Box<Update>),
    /// Nothing newer, or a release whose rollout does not reach it.
    Nothing,
    /// A release with no build for this system.
    NoBuild,
}

pub(crate) async fn find<R: Runtime>(
    app: &AppHandle<R>,
    endpoint: Option<&Url>,
) -> Result<Found, String> {
    let mut builder = app.updater_builder();
    if let Some(endpoint) = endpoint {
        crate::net::require_secure(endpoint)?;
        builder = builder
            .endpoints(vec![endpoint.clone()])
            .map_err(|e| e.to_string())?;
    }
    let updater = builder.build().map_err(|e| e.to_string())?;
    let update = match updater.check().await {
        Ok(update) => update,
        // A release that names no build for this system is no update for
        // it, not a failure: the feed may serve one platform only.
        Err(
            error @ (tauri_plugin_updater::Error::TargetNotFound(_)
            | tauri_plugin_updater::Error::TargetsNotFound(_)),
        ) => {
            log::info!("no shell update for this system: {error}");
            return Ok(Found::NoBuild);
        }
        Err(error) => return Err(error.to_string()),
    };
    Ok(
        match update.filter(|update| reaches(app, &update.raw_json)) {
            Some(update) => Found::Update(Box::new(update)),
            None => Found::Nothing,
        },
    )
}

/// Whether the release's rollout reaches this installation.
fn reaches<R: Runtime>(app: &AppHandle<R>, raw_json: &serde_json::Value) -> bool {
    let Some(share) = rollout_of(raw_json) else {
        return true;
    };
    let Ok(dir) = app.path().app_data_dir() else {
        return true;
    };
    let reached = crate::rollout::includes(crate::rollout::bucket(&dir), Some(share));
    if !reached {
        log::info!("shell update held back by its rollout ({share}%)");
    }
    reached
}

fn rollout_of(raw_json: &serde_json::Value) -> Option<u64> {
    raw_json
        .get(ROLLOUT_FIELD)
        .and_then(serde_json::Value::as_u64)
}

/// Download, verify and install `update`, reporting progress as
/// (received, total) at most once per percent (or MiB when the size is
/// unknown). Never restarts the app.
pub(crate) async fn download_and_install(
    update: Update,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<(), String> {
    let mut received: u64 = 0;
    let mut reported: u64 = 0;
    update
        .restart_after_install(false)
        .download_and_install(
            |chunk, total| {
                received += chunk as u64;
                let step = total.map_or(1 << 20, |total| (total / 100).max(1));
                if received - reported >= step {
                    reported = received;
                    progress(received, total);
                }
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())
}

/// The app state of standalone shell updates: the last [`ShellStatus`] and
/// the update [`check`] found. `app.manage(State::new())` before
/// [`check`]. An app that also updates its frontend uses
/// `tauron::updates` instead.
#[derive(Default)]
pub struct State {
    endpoint: Option<Url>,
    status: Mutex<ShellStatus>,
    pending: Mutex<Option<Update>>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("endpoint", &self.endpoint)
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl State {
    /// Checks against the plugin's configured endpoints.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks against `endpoint` instead, e.g. a test feed.
    #[must_use]
    pub fn endpoint(mut self, endpoint: Url) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// The last status.
    pub fn status(&self) -> ShellStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

/// Look for a newer shell in the background; never installs. Does nothing
/// while a check or an installation runs, after an installation, or
/// without a managed [`State`].
pub fn check<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<State>() else {
        return;
    };
    if !begin(&state, ShellStatus::Checking) {
        return;
    }
    let _ = app.emit(EVENT, ShellStatus::Checking);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<State>();
        let status = match find(&app, state.endpoint.as_ref()).await {
            Ok(Found::Update(update)) => {
                let status = ShellStatus::available(&update);
                if let Ok(mut pending) = state.pending.lock() {
                    *pending = Some(*update);
                }
                status
            }
            Ok(found @ (Found::Nothing | Found::NoBuild)) => {
                if let Ok(mut pending) = state.pending.lock() {
                    *pending = None;
                }
                match found {
                    Found::NoBuild => ShellStatus::NoBuild,
                    _ => ShellStatus::UpToDate,
                }
            }
            Err(error) => {
                log::warn!("shell update check failed: {error}");
                ShellStatus::Failed { error }
            }
        };
        set(&app, status);
    });
}

/// Install the update [`check`] found, in the background. Does nothing
/// without one.
pub fn install<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<State>() else {
        return;
    };
    let Some(update) = state.pending.lock().ok().and_then(|mut p| p.take()) else {
        return;
    };
    let version = update.version.clone();
    let downloading = ShellStatus::Downloading {
        version: version.clone(),
        received: 0,
        total: None,
    };
    if !begin(&state, downloading.clone()) {
        if let Ok(mut pending) = state.pending.lock() {
            *pending = Some(update);
        }
        return;
    }
    let _ = app.emit(EVENT, downloading);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let progress_app = app.clone();
        let progress_version = version.clone();
        let result = download_and_install(update, move |received, total| {
            set(
                &progress_app,
                ShellStatus::Downloading {
                    version: progress_version.clone(),
                    received,
                    total,
                },
            );
        })
        .await;
        let status = match result {
            Ok(()) => ShellStatus::Installed { version },
            Err(error) => {
                log::warn!("shell update failed: {error}");
                ShellStatus::Failed { error }
            }
        };
        set(&app, status);
    });
}

/// Record that shell update checks are turned off.
pub fn disable<R: Runtime>(app: &AppHandle<R>) {
    set(app, ShellStatus::Disabled);
}

/// Move to `next` unless a check or an installation runs or a shell is
/// installed and waits for a restart.
fn begin(state: &State, next: ShellStatus) -> bool {
    let Ok(mut status) = state.status.lock() else {
        return false;
    };
    if busy(&status) {
        return false;
    }
    *status = next;
    true
}

/// A check or an installation runs, or a shell waits for a restart.
pub(crate) fn busy(status: &ShellStatus) -> bool {
    matches!(
        status,
        ShellStatus::Checking | ShellStatus::Downloading { .. } | ShellStatus::Installed { .. }
    )
}

fn set<R: Runtime>(app: &AppHandle<R>, status: ShellStatus) {
    if let Some(state) = app.try_state::<State>()
        && let Ok(mut current) = state.status.lock()
    {
        *current = status.clone();
    }
    let _ = app.emit(EVENT, status);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontend_version_from_update_json() {
        let raw = serde_json::json!({"version": "0.4.0", "frontendVersion": "0.6.0"});
        assert_eq!(frontend_version_of(&raw).as_deref(), Some("0.6.0"));
        let raw = serde_json::json!({"version": "0.4.0", "frontendVersion": "six"});
        assert_eq!(frontend_version_of(&raw), None);
        let raw = serde_json::json!({"version": "0.4.0"});
        assert_eq!(frontend_version_of(&raw), None);
    }

    #[test]
    fn rollout_from_update_json() {
        assert_eq!(rollout_of(&serde_json::json!({"rollout": 25})), Some(25));
        assert_eq!(rollout_of(&serde_json::json!({"rollout": "25"})), None);
        assert_eq!(rollout_of(&serde_json::json!({})), None);
    }

    #[test]
    fn no_build_is_its_own_state() {
        let json = serde_json::to_string(&ShellStatus::NoBuild).unwrap();
        assert_eq!(json, r#"{"state":"no-build"}"#);
        assert!(!busy(&ShellStatus::NoBuild));
    }

    #[test]
    fn status_json() {
        let status = ShellStatus::Available {
            version: "0.4.0".into(),
            frontend_version: Some("0.6.0".into()),
            notes: None,
        };
        assert_eq!(
            serde_json::to_string(&status).unwrap(),
            r#"{"state":"available","version":"0.4.0","frontendVersion":"0.6.0"}"#
        );
        let status = ShellStatus::Downloading {
            version: "0.4.0".into(),
            received: 5,
            total: None,
        };
        assert_eq!(
            serde_json::to_string(&status).unwrap(),
            r#"{"state":"downloading","version":"0.4.0","received":5}"#
        );
    }

    #[test]
    fn installed_shell_blocks_further_checks() {
        assert!(busy(&ShellStatus::Installed {
            version: "0.4.0".into()
        }));
        assert!(!busy(&ShellStatus::Failed {
            error: String::new()
        }));
        assert!(!busy(&ShellStatus::UpToDate));
    }
}
