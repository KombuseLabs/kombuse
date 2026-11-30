//! Shell and frontend updates as one state, for an app that ships both.
//!
//! [`check`] asks for a newer shell first, then for a newer frontend:
//!
//! 1. If a shell update is available and the frontend it embeds is not
//!    older than the newest frontend on the feed, no frontend is
//!    downloaded: the frontend status is `via-shell`.
//! 2. A frontend that needs a newer shell is reported as `needs-shell`.
//!    Once [`install_shell`] has installed the new shell, the newest
//!    frontend that shell can run is installed against the new shell's
//!    version and activated, so the next start brings both. If the old
//!    shell starts instead, it refuses that package and serves its
//!    embedded frontend.
//! 3. Otherwise the frontend is updated as [`updater::spawn`] does.
//!
//! `restartNeeded` is true once a new frontend is ready, a yanked one was
//! rolled back, or a new shell is installed. Nothing here opens a dialog or restarts the app; checks run
//! when the app calls [`check`].
//!
//! The state is [`State`] (`state.updates()`) and the event [`EVENT`],
//! both an [`Updates`]:
//!
//! ```json
//! { "shell":    {"state":"available","version":"0.4.0","frontendVersion":"0.6.0"},
//!   "frontend": {"state":"needs-shell","version":"0.6.0","minShellVersion":"0.4.0"},
//!   "restartNeeded": false }
//! ```
//!
//! [`updater::spawn`]: crate::updater::spawn

use std::sync::Mutex;

use semver::Version;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime, Url};
use tauri_plugin_updater::Update;

use crate::frontend::{Selection, Versions};
use crate::shell::{self, ShellStatus};
use crate::updater::{self, Status, Updater};

/// The event a UI listens to; its payload is an [`Updates`].
pub const EVENT: &str = "updates";

/// Both updates. Serialized in camel case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Updates {
    /// The shell update.
    pub shell: ShellStatus,
    /// The frontend update.
    pub frontend: Status,
    /// A new frontend is ready or a new shell is installed; a restart uses
    /// them.
    pub restart_needed: bool,
}

impl Updates {
    fn new(shell: ShellStatus, frontend: Status) -> Self {
        let restart_needed = matches!(shell, ShellStatus::Installed { .. })
            || matches!(frontend, Status::Ready { .. } | Status::Yanked { .. });
        Self {
            shell,
            frontend,
            restart_needed,
        }
    }
}

/// A shell that is installed and used from the next start.
#[derive(Debug, Clone)]
struct InstalledShell {
    version: Version,
    /// The frontend it embeds, if its `update.json` says.
    frontend: Option<Version>,
}

#[derive(Default)]
struct Inner {
    updates: Updates,
    busy: bool,
    pending: Option<Update>,
    installed: Option<InstalledShell>,
}

/// The app state of coordinated updates. `app.manage(State::new(…))`
/// before [`check`]; the app also registers `tauri-plugin-updater`.
pub struct State {
    updater: Updater,
    running: String,
    endpoint: Option<Url>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("updater", &self.updater)
            .field("running", &self.running)
            .field("endpoint", &self.endpoint)
            .field("updates", &self.updates())
            .finish_non_exhaustive()
    }
}

impl State {
    /// Updates for a shell that serves `selection`, looking for frontends
    /// as `updater` says and for shells at the plugin's endpoints.
    #[must_use]
    pub fn new(updater: Updater, selection: &Selection) -> Self {
        Self {
            updater,
            running: selection.version().to_owned(),
            endpoint: None,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Look for shells at `endpoint` instead, e.g. a test feed.
    #[must_use]
    pub fn shell_endpoint(mut self, endpoint: Url) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// The last state.
    pub fn updates(&self) -> Updates {
        self.inner
            .lock()
            .map(|inner| inner.updates.clone())
            .unwrap_or_default()
    }
}

/// Check for a newer shell, then for a newer frontend, in the background;
/// installs a frontend (rules in the module documentation), never a shell.
/// Does nothing while a check or an installation runs, or without a
/// managed [`State`].
pub fn check<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<State>() else {
        return;
    };
    let installed = {
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        if inner.busy {
            return;
        }
        inner.busy = true;
        inner.installed.clone()
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<State>();
        // A shell installed in this session waits for the restart; the
        // frontend is checked against it.
        let shell = if let Some(installed) = &installed {
            ShellStatus::Installed {
                version: installed.version.to_string(),
            }
        } else {
            publish(&app, |u| {
                u.shell = ShellStatus::Checking;
                u.frontend = Status::Checking;
            });
            match shell::find(&app, state.endpoint.as_ref()).await {
                Ok(shell::Found::Update(update)) => {
                    let status = ShellStatus::available(&update);
                    if let Ok(mut inner) = state.inner.lock() {
                        inner.pending = Some(*update);
                    }
                    status
                }
                Ok(found @ (shell::Found::Nothing | shell::Found::NoBuild)) => {
                    if let Ok(mut inner) = state.inner.lock() {
                        inner.pending = None;
                    }
                    match found {
                        shell::Found::NoBuild => ShellStatus::NoBuild,
                        _ => ShellStatus::UpToDate,
                    }
                }
                Err(error) => {
                    log::warn!("shell update check failed: {error}");
                    ShellStatus::Failed { error }
                }
            }
        };
        publish(&app, |u| {
            u.shell = shell.clone();
            u.frontend = Status::Checking;
        });

        let versions = match &installed {
            Some(installed) => after_shell(&state.updater.frontends.versions, installed),
            None => state.updater.frontends.versions.clone(),
        };
        let frontend = frontend_step(&app, &state, &shell, versions).await;
        finish(&app, shell, frontend);
    });
}

/// Install the shell update [`check`] found, then the newest frontend the
/// new shell can run, in the background. Does nothing without one, or while
/// a check or an installation runs.
pub fn install_shell<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<State>() else {
        return;
    };
    let update = {
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        if inner.busy {
            return;
        }
        let Some(update) = inner.pending.take() else {
            return;
        };
        inner.busy = true;
        update
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<State>();
        let version = update.version.clone();
        let frontend_version = shell::frontend_version(&update);
        let downloading = |received, total| ShellStatus::Downloading {
            version: version.clone(),
            received,
            total,
        };
        publish(&app, |u| u.shell = downloading(0, None));
        let progress_app = app.clone();
        let progress = |received, total| {
            let status = downloading(received, total);
            publish(&progress_app, |u| u.shell = status);
        };
        let shell = match shell::download_and_install(update, progress).await {
            Ok(()) => ShellStatus::Installed {
                version: version.clone(),
            },
            Err(error) => {
                log::warn!("shell update failed: {error}");
                let frontend = state.updates().frontend;
                finish(&app, ShellStatus::Failed { error }, frontend);
                return;
            }
        };
        let Ok(new_shell) = Version::parse(&version) else {
            let frontend = state.updates().frontend;
            finish(&app, shell, frontend);
            return;
        };
        let installed = InstalledShell {
            version: new_shell,
            frontend: frontend_version.and_then(|v| Version::parse(&v).ok()),
        };
        if let Ok(mut inner) = state.inner.lock() {
            inner.installed = Some(installed.clone());
        }
        publish(&app, |u| {
            u.shell = shell.clone();
            u.frontend = Status::Checking;
        });
        let versions = after_shell(&state.updater.frontends.versions, &installed);
        let frontend = frontend_step(&app, &state, &shell, versions).await;
        finish(&app, shell, frontend);
    });
}

/// Record that update checks are turned off.
pub fn disable<R: Runtime>(app: &AppHandle<R>) {
    publish(app, |u| {
        u.shell = ShellStatus::Disabled;
        u.frontend = Status::Disabled;
    });
}

/// The versions a frontend is checked against once `installed` runs.
fn after_shell(current: &Versions, installed: &InstalledShell) -> Versions {
    Versions {
        shell: installed.version.clone(),
        embedded_frontend: installed
            .frontend
            .clone()
            .unwrap_or_else(|| current.embedded_frontend.clone()),
    }
}

/// The frontend half of a check, given the shell's status and the versions
/// to check against.
async fn frontend_step<R: Runtime>(
    app: &AppHandle<R>,
    state: &State,
    shell: &ShellStatus,
    versions: Versions,
) -> Status {
    let updater = state.updater.clone();
    let running = state.running.clone();
    let shell = shell.clone();
    let download_app = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let entries = updater::fetch(&updater)?;
        let floor = updater::floor(&versions, &running)?;
        let skip = updater
            .frontends
            .base
            .as_deref()
            .map(updater::Skip::read)
            .unwrap_or_default();
        let newest = updater::newest(&entries, &floor, &versions.shell, &skip)
            .newest()
            .cloned();
        // A yanked active frontend is rolled back even when the shell
        // update brings a newer one: the user may not install it.
        let yanked = updater::withdraw_yanked(&updater, &versions, &entries)?;
        if let Some(status) = via_shell(&shell, newest.as_ref()) {
            return Ok(yanked.map_or(status, |(version, fallback)| Status::Yanked {
                version,
                fallback,
            }));
        }
        let outcome = updater::apply(&updater, &versions, &running, &entries, |v| {
            publish(&download_app, |u| {
                u.frontend = Status::Downloading { version: v.into() };
            });
        })?;
        Ok(after_apply(&shell, &versions, &running, &outcome.status()))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|result: Result<Status, String>| result);
    result.unwrap_or_else(|error| {
        log::warn!("frontend update failed: {error}");
        Status::Failed { error }
    })
}

/// Rule 1: an available shell update brings a frontend not older than the
/// newest on the feed, so none is downloaded.
fn via_shell(shell: &ShellStatus, newest: Option<&Version>) -> Option<Status> {
    let ShellStatus::Available {
        frontend_version: Some(frontend),
        ..
    } = shell
    else {
        return None;
    };
    let frontend_parsed = Version::parse(frontend).ok()?;
    let newest = newest?;
    (&frontend_parsed >= newest).then(|| Status::ViaShell {
        version: frontend.clone(),
    })
}

/// After a shell is installed and nothing was downloaded, the frontend it
/// embeds is the news, if it is newer than the one running.
fn after_apply(shell: &ShellStatus, versions: &Versions, running: &str, status: &Status) -> Status {
    let installed = matches!(shell, ShellStatus::Installed { .. });
    let newer = Version::parse(running).is_ok_and(|r| versions.embedded_frontend > r);
    if installed && newer && *status == Status::UpToDate {
        return Status::ViaShell {
            version: versions.embedded_frontend.to_string(),
        };
    }
    status.clone()
}

fn finish<R: Runtime>(app: &AppHandle<R>, shell: ShellStatus, frontend: Status) {
    if let Some(state) = app.try_state::<State>()
        && let Ok(mut inner) = state.inner.lock()
    {
        inner.busy = false;
    }
    publish(app, |u| {
        u.shell = shell;
        u.frontend = frontend;
    });
}

/// Change the state and emit it.
fn publish<R: Runtime>(app: &AppHandle<R>, change: impl FnOnce(&mut Updates)) {
    let Some(state) = app.try_state::<State>() else {
        return;
    };
    let updates = {
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        let mut next = inner.updates.clone();
        change(&mut next);
        inner.updates = Updates::new(next.shell, next.frontend);
        inner.updates.clone()
    };
    let _ = app.emit(EVENT, updates);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    fn available(frontend: Option<&str>) -> ShellStatus {
        ShellStatus::Available {
            version: "0.4.0".into(),
            frontend_version: frontend.map(Into::into),
            notes: None,
        }
    }

    #[test]
    fn shell_brings_the_newest_frontend() {
        let shell = available(Some("0.6.0"));
        assert_eq!(
            via_shell(&shell, Some(&v("0.6.0"))),
            Some(Status::ViaShell {
                version: "0.6.0".into()
            })
        );
        assert_eq!(via_shell(&shell, Some(&v("0.7.0"))), None);
        assert_eq!(via_shell(&shell, None), None);
        assert_eq!(via_shell(&available(None), Some(&v("0.1.0"))), None);
        assert_eq!(via_shell(&ShellStatus::UpToDate, Some(&v("0.1.0"))), None);
    }

    #[test]
    fn versions_after_a_shell_update() {
        let current = Versions::parse("0.3.0", "0.5.0").unwrap();
        let installed = InstalledShell {
            version: v("0.4.0"),
            frontend: Some(v("0.6.0")),
        };
        assert_eq!(
            after_shell(&current, &installed),
            Versions::parse("0.4.0", "0.6.0").unwrap()
        );
        let unknown = InstalledShell {
            version: v("0.4.0"),
            frontend: None,
        };
        assert_eq!(
            after_shell(&current, &unknown),
            Versions::parse("0.4.0", "0.5.0").unwrap()
        );
    }

    #[test]
    fn installed_shell_reports_its_frontend() {
        let installed = ShellStatus::Installed {
            version: "0.4.0".into(),
        };
        let versions = Versions::parse("0.4.0", "0.6.0").unwrap();
        assert_eq!(
            after_apply(&installed, &versions, "0.5.0", &Status::UpToDate),
            Status::ViaShell {
                version: "0.6.0".into()
            }
        );
        let ready = Status::Ready {
            version: "0.7.0".into(),
        };
        assert_eq!(after_apply(&installed, &versions, "0.5.0", &ready), ready);
        assert_eq!(
            after_apply(
                &ShellStatus::UpToDate,
                &versions,
                "0.5.0",
                &Status::UpToDate
            ),
            Status::UpToDate
        );
    }

    #[test]
    fn updates_json() {
        let updates = Updates::new(
            available(Some("0.6.0")),
            Status::NeedsShell {
                version: "0.6.0".into(),
                min_shell_version: "0.4.0".into(),
            },
        );
        assert_eq!(
            serde_json::to_string(&updates).unwrap(),
            concat!(
                r#"{"shell":{"state":"available","version":"0.4.0","frontendVersion":"0.6.0"},"#,
                r#""frontend":{"state":"needs-shell","version":"0.6.0","minShellVersion":"0.4.0"},"#,
                r#""restartNeeded":false}"#
            )
        );
        let back: Updates =
            serde_json::from_str(&serde_json::to_string(&updates).unwrap()).unwrap();
        assert_eq!(back, updates);
        let restart = Updates::new(
            ShellStatus::Installed {
                version: "0.4.0".into(),
            },
            Status::UpToDate,
        );
        assert!(restart.restart_needed);
    }
}
