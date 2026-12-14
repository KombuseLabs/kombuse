//! The environment service: a registry of projects, definition selections and
//! prepared workspaces, served over the local framing (`room::rpc`) to native
//! desktop clients of the same user. It owns selection and preparation
//! records; preparation, sessions and connections are `room::prepare`'s, and
//! what a host adds to them (an editor, the program that owns sessions) comes
//! through [`Host`]. The protocol keeps the name and methods it had in kai
//! (`kai-desktop-rpc/1`, `environment_definitions_v1`).
use crate::rpc;
use anyhow::{Context, Result, ensure};
use room::definition::{Resolved, Resolver, Roots};
use room::prepare::Request;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

/// The protocol every envelope of this service names.
pub const FORMAT: &str = "room-rpc/1";
/// The protocol's first name, still accepted; an answer names what its
/// request named.
pub const LEGACY_FORMAT: &str = "kai-desktop-rpc/1";

/// One thing a host can add to a preparation, as the view's `offers`
/// lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    /// Its name in `environment.prepare`'s `with`.
    pub name: String,
    /// Its name for people.
    pub label: String,
    /// Whether the host can open it for a ready copy prepared with it (a
    /// client may show a way to; the host's own program does it).
    pub opens: bool,
    /// What it is to the copy: an agent, which talks to a model, or a tool.
    pub kind: OfferKind,
    /// The model API an agent speaks, in the host's words (such as
    /// `anthropic-messages`), so a client can tell whether a key for it is
    /// there; absent for a tool, and for an agent whose host does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
}

/// What an [`Offer`] is to the copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfferKind {
    /// A program that talks to a model for the copy's user.
    Agent,
    /// Anything else the host adds.
    Tool,
}

impl Offer {
    /// A tool `name`, shown as `label`, that the host opens or not.
    pub fn new(name: impl Into<String>, label: impl Into<String>, opens: bool) -> Offer {
        Offer {
            name: name.into(),
            label: label.into(),
            opens,
            kind: OfferKind::Tool,
            api: None,
        }
    }

    /// An agent `name`, shown as `label`, that the host opens or not, and
    /// that speaks the model API `api`.
    pub fn agent(
        name: impl Into<String>,
        label: impl Into<String>,
        opens: bool,
        api: impl Into<String>,
    ) -> Offer {
        Offer {
            kind: OfferKind::Agent,
            api: Some(api.into()),
            ..Offer::new(name, label, opens)
        }
    }
}

/// A future the service drives to its end on its runtime.
pub type HostFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + 'a>>;

/// What the program hosting the service adds: its own inputs' check, the
/// preparation with its caller, the program that owns sessions, and opening a
/// ready workspace in its editor.
pub trait Host: Send + Sync {
    /// Check the host's fields of the installation's runtime configuration.
    fn check(&self, config: &room::prepare::Config) -> Result<()>;
    /// Prepare one copy (`room::prepare::prepare` with the host's caller);
    /// `origin` is the project's when it is a clone.
    fn prepare<'a>(
        &'a self,
        definition: Resolved,
        project: &'a Path,
        origin: Option<&'a room::import::Origin>,
        config: room::prepare::Config,
        directory: &'a Path,
    ) -> HostFuture<'a, ()>;
    /// Start one detached owner (`room::prepare::start` with the host's
    /// commands). `egress` is the way out granted at this start
    /// ([`Host::egress`]); the host puts it into the session it hands
    /// (`room::prepare::Session::egress`), so that the copy reaches out
    /// through it and its shells get the proxy variables. `owner` names the
    /// copy as its running machine is listed (`microvm::machines`); the
    /// host puts it into the session too (`room::prepare::Session::owner`).
    fn start<'a>(
        &'a self,
        directory: &'a Path,
        request: &'a Request,
        egress: Option<&'a microvm::spec::Egress>,
        owner: &'a microvm::spec::Owner,
    ) -> HostFuture<'a, microvm::workspace::Receipt>;
    /// The egress granted for a start: asked at every start with the
    /// runtime configuration as its file holds it then, so a grant made
    /// after a copy was prepared, or while the service runs, reaches the
    /// copy's next start, and a removed one leaves it. By default the
    /// configuration's `ways_out.egress`.
    fn egress(&self, config: &room::prepare::Config) -> Result<Option<microvm::spec::Egress>> {
        Ok(config.ways_out.egress.clone())
    }
    /// Open a ready copy in the host's editor.
    fn open<'a>(&'a self, directory: &'a Path) -> HostFuture<'a, ()>;
    /// The ssh connection of a ready copy (`room::prepare::connection` with
    /// the host's commands).
    fn connection(&self, directory: &Path) -> Result<room::prepare::Connection>;
    /// What the host can add to a preparation now ([`Offer`]: the name
    /// for `environment.prepare`'s `with`, a label, whether it opens), the
    /// view's `offers`; none by default. Asked again for every request, so
    /// it may change while the service runs.
    fn offers(&self, _config: &room::prepare::Config) -> Vec<Offer> {
        vec![]
    }
    /// Prepare one copy with `with`, names [`Host::offers`] gave; the
    /// default takes none and calls [`Host::prepare`].
    fn prepare_with<'a>(
        &'a self,
        definition: Resolved,
        project: &'a Path,
        origin: Option<&'a room::import::Origin>,
        config: room::prepare::Config,
        directory: &'a Path,
        with: &'a [String],
    ) -> HostFuture<'a, ()> {
        if with.is_empty() {
            self.prepare(definition, project, origin, config, directory)
        } else {
            Box::pin(async { anyhow::bail!("this host adds nothing to a preparation") })
        }
    }
    /// Prepare one copy with either a single `origin` or multi-repository
    /// `origins` plus optional `with` offers; the default delegates to
    /// [`Host::prepare_with`] when `origins` is empty.
    #[allow(clippy::too_many_arguments)]
    fn prepare_with_origins<'a>(
        &'a self,
        definition: Resolved,
        project: &'a Path,
        origin: Option<&'a room::import::Origin>,
        origins: &'a [room::import::Origin],
        config: room::prepare::Config,
        directory: &'a Path,
        with: &'a [String],
    ) -> HostFuture<'a, ()> {
        if origins.is_empty() {
            self.prepare_with(definition, project, origin, config, directory, with)
        } else {
            Box::pin(async {
                anyhow::bail!("this host does not support multi-repository preparation")
            })
        }
    }
    /// Give the stopped or never started copy in `directory` new layers
    /// from the host as it is now (`room::prepare::relayer` with the host's
    /// caller, under `request_id`): `prepared` is the copy's record,
    /// `current` the runtime configuration as its file holds it now, from
    /// which the host takes the caller fields the copy is to have. Refused
    /// by default.
    fn relayer<'a>(
        &'a self,
        _prepared: &'a room::prepare::Prepared,
        _current: room::prepare::Config,
        _directory: &'a Path,
        _request_id: &'a str,
    ) -> HostFuture<'a, ()> {
        Box::pin(async { anyhow::bail!("this host cannot give a copy new layers") })
    }
    /// What the host says about a copy it prepared, as the copy's `host`
    /// object in the view, as it is; asked when its preparation succeeded,
    /// again when it was given new layers, and for every copy each time the
    /// service starts, so a copy prepared before the host described it, or
    /// described in an earlier form, is described as the host is now.
    /// `None` when the host cannot read the copy (the copy keeps what it
    /// had); an empty object when it read it and found nothing to say.
    /// Nothing by default.
    fn describe(&self, _directory: &Path) -> Option<serde_json::Map<String, Value>> {
        None
    }
}

/// The most names one preparation takes in `with`.
const MAX_WITH: usize = 8;

/// Installation-owned inputs, unavailable to the webview.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Private persistent environment registry; separate from legacy workspaces.
    pub registry: PathBuf,
    /// Private RPC socket directory.
    pub runtime_dir: PathBuf,
    /// Explicit local runtime inputs.
    pub runtime_config: PathBuf,
    /// Optional explicit global definition root; otherwise use XDG/HOME.
    pub global: Option<PathBuf>,
    /// Optional base URL of a text environment catalog API.
    #[serde(default)]
    pub catalog_url: Option<String>,
}
impl Config {
    /// Read a bounded private installation configuration.
    pub fn read(path: &Path) -> Result<Self> {
        let c: Self = serde_json::from_value(rpc::read_private(path, 65536)?)?;
        ensure!(
            [&c.registry, &c.runtime_dir, &c.runtime_config]
                .iter()
                .all(|p| p.is_absolute())
                && c.global.as_ref().is_none_or(|p| p.is_absolute()),
            "environment paths must be absolute"
        );
        if let Some(url) = &c.catalog_url {
            ensure!(
                room::catalog::allowed_url(url),
                "catalog_url must use https:// or loopback http://"
            );
        }
        Ok(c)
    }
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    projects: BTreeMap<String, room::import::Source>,
    selected_project: Option<String>,
    selections: BTreeMap<String, Selection>,
    workspaces: BTreeMap<String, Workspace>,
    receipts: BTreeMap<String, (String, Value)>,
    #[serde(default)]
    catalog_url: Option<String>,
    /// Baseline captures by their request id; absent from older registries.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    baselines: BTreeMap<String, Baseline>,
    /// Clones of repositories by their clone id (`source.clone`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    clones: BTreeMap<String, Clone>,
}
/// One requested repository entry for a multi-repository `source.clone`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CloneRepo {
    url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}
/// One clone of one or more repositories into the registry, which becomes a project.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Clone {
    url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    repos: Vec<CloneRepo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    allow_hosts: Vec<String>,
    created_ms: u64,
    /// `cloning`, `ready` or `failed`.
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    origins: Vec<room::import::Origin>,
    /// The definition chosen for the new project, and why (`room::definition::Choice`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    choice: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}
impl Clone {
    fn record(&self, clone_id: &str) -> Value {
        let mut out = json!({"clone_id":clone_id,"url":self.url,"reference":self.reference,"created_ms":self.created_ms,"state":self.state,"project_id":self.project_id,"commit":self.commit,"choice":self.choice,"error":self.error});
        if !self.repos.is_empty() {
            out["repos"] = serde_json::to_value(&self.repos).unwrap_or(Value::Null);
        }
        if !self.origins.is_empty() {
            out["origins"] = serde_json::to_value(&self.origins).unwrap_or(Value::Null);
        }
        out
    }
}
/// One capture of a stopped workspace's head into the baseline store.
#[derive(Clone, Serialize, Deserialize)]
struct Baseline {
    workspace_id: String,
    definition_id: String,
    source_revision: String,
    created_ms: u64,
    /// `capturing`, `ready` or `failed`.
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baseline_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}
impl Baseline {
    fn record(&self, capture_id: &str) -> Value {
        json!({"capture_id":capture_id,"baseline_id":self.baseline_id,"workspace_id":self.workspace_id,"definition_id":self.definition_id,"source_revision":self.source_revision,"head_sha256":self.head_sha256,"tree_sha256":self.tree_sha256,"created_ms":self.created_ms,"state":self.state,"error":self.error})
    }
}
/// The baseline id, a contract (kai-comparison/1 binds it): lowercase hex
/// SHA-256 of the canonical JSON of `[workspace_id, head_sha256, tree_sha256]`.
pub fn baseline_id(workspace_id: &str, head_sha256: &str, tree_sha256: &str) -> Result<String> {
    digest(&json!([workspace_id, head_sha256, tree_sha256]))
}
#[derive(Clone, Serialize, Deserialize)]
struct Selection {
    definition_id: String,
    reference: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Workspace {
    project_id: String,
    definition_id: String,
    reference: String,
    source_revision: String,
    name: String,
    phase: String,
    revision: u64,
    generation: u64,
    error: Option<String>,
    job: Option<Job>,
    #[serde(default)]
    deletion_committed: bool,
    /// What the host said about the prepared copy ([`Host::describe`]);
    /// `None` when it never did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host: Option<serde_json::Map<String, Value>>,
}
impl Workspace {
    /// The host's fields of the copy in its view record, when the host
    /// described it: `{}` when it found nothing, absent when it never did.
    fn describe(&self, record: &mut Value) {
        if let Some(host) = &self.host {
            record["host"] = Value::Object(host.clone());
        }
    }
    /// Whether this copy keeps another from starting: it runs, or the
    /// service is still working on it. One guest may be active at a time.
    fn active(&self) -> bool {
        self.job.is_some()
            || !matches!(
                self.phase.as_str(),
                "prepared" | "stopped" | "failed" | "removed" | "deleted"
            )
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Job {
    action: String,
    request_id: String,
    runtime_revision: Option<u64>,
    /// Process-local captured definition of a `prepare` job: restarts never
    /// resume in-flight preparations, so this is omitted from the strict
    /// canonical registry encoding (which rejects floats in unapplied
    /// `customizations` namespaces).
    #[serde(default, skip_serializing)]
    definition: Option<Resolved>,
    /// What the host adds to a preparation ([`Host::prepare_with`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    with: Vec<String>,
}
struct Store {
    config: Config,
    runtime: room::prepare::Config,
    state: State,
    /// What the host offers now ([`Host::offers`]), set before each request.
    offers: Vec<Offer>,
    _lease: Lease,
}
impl Store {
    /// The runtime configuration as its file holds it now, for what is
    /// decided at each start (the egress); the rest of it was read when the
    /// service started.
    fn current_runtime(&self) -> Result<room::prepare::Config> {
        let runtime: room::prepare::Config =
            serde_json::from_value(rpc::read_private(&self.config.runtime_config, 1024 * 1024)?)
                .context("runtime configuration")?;
        Ok(runtime)
    }
}
fn private_dir(p: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(p) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    rpc::private_directory(p)?;
    Ok(())
}
/// An exclusive `flock` on a lock file, released when dropped.
///
/// Released explicitly (`LOCK_UN`), not by closing the file: a `flock`
/// belongs to the open file, which a child forked by any thread of this
/// process shares until its exec closes the copy (`O_CLOEXEC`). Closing
/// alone left the lock held for that moment, and a service opened again
/// right after found it "already running" (seen in the tests, on Linux and
/// macOS, about once in five full runs).
#[derive(Debug)]
struct Lease(File);
impl Drop for Lease {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
fn lock(p: &Path) -> Result<Lease> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file()
            && m.nlink() == 1
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o777 == 0o600,
        "unsafe environment lock"
    );
    ensure!(
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "environment service already running"
    );
    Ok(Lease(f))
}
fn digest(v: &Value) -> Result<String> {
    Ok(microvm::hash::sha256_bytes(&rpc::canonical(v)?))
}
fn id(project: &str, reference: &str) -> Result<String> {
    digest(&json!([project, reference]))
}
fn exact(p: &Value, keys: &[&str]) -> Result<()> {
    ensure!(
        p.as_object()
            .is_some_and(|m| m.len() == keys.len() && keys.iter().all(|k| m.contains_key(*k))),
        "unexpected parameters"
    );
    Ok(())
}
fn text<'a>(p: &'a Value, k: &str) -> Result<&'a str> {
    p[k].as_str().context("missing string parameter")
}
impl Store {
    #[cfg(test)]
    fn open(config: Config) -> Result<Self> {
        Self::open_checked(config, &|_| Ok(()))
    }
    fn open_checked(
        config: Config,
        check: &dyn Fn(&room::prepare::Config) -> Result<()>,
    ) -> Result<Self> {
        private_dir(&config.registry)?;
        let lease = lock(&config.registry.join("service.lock"))?;
        private_dir(&config.registry.join("workspaces"))?;
        let runtime =
            serde_json::from_value(rpc::read_private(&config.runtime_config, 1024 * 1024)?)?;
        // The host's fields must be complete and nothing else beside the runtime's.
        check(&runtime)?;
        let path = config.registry.join("state.json");
        let state = if path.exists() {
            serde_json::from_value(rpc::read_private(&path, 16 * 1024 * 1024)?)?
        } else {
            State::default()
        };
        let mut s = Self {
            config,
            runtime,
            state,
            offers: vec![],
            _lease: lease,
        };
        room::definition::builtin::install(&s.builtin_root())?;
        // A clone interrupted by a restart is not resumed; its partial
        // directory is retained as evidence.
        for c in s.state.clones.values_mut() {
            if c.state == "cloning" {
                c.state = "failed".into();
                c.error = Some("Cloning was interrupted. Clone again.".into());
            }
        }
        // Preparation has external image steps. Never silently rerun a partially prepared copy.
        for w in s.state.workspaces.values_mut() {
            if w.job.as_ref().is_some_and(|j| j.action == "prepare") {
                w.phase = "failed".into();
                w.error = Some(
                    "Preparation was interrupted. Prepare a new copy; previous data is retained."
                        .into(),
                );
                w.job = None;
                w.revision += 1;
            }
        }
        s.save()?;
        Ok(s)
    }
    fn save(&self) -> Result<()> {
        let v = serde_json::to_value(&self.state)?;
        ensure!(
            rpc::canonical(&v)?.len() < 16 * 1024 * 1024,
            "environment registry is full"
        );
        rpc::persist(&self.config.registry.join("state.json"), &v)?;
        Ok(())
    }
    fn root(&self, id: &str) -> PathBuf {
        self.config.registry.join("workspaces").join(id)
    }
    /// When the copy `id` was prepared: the time its record
    /// (`prepared.json`, written once, as the last step of a preparation)
    /// was written, in milliseconds since the epoch. `None` before the
    /// record exists or when the file system does not say.
    fn prepared_ms(&self, id: &str) -> Option<u64> {
        let modified = fs::metadata(self.root(id).join("prepared.json"))
            .and_then(|m| m.modified())
            .ok()?;
        let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
        u64::try_from(since.as_millis()).ok()
    }
    fn builtin_root(&self) -> PathBuf {
        self.config.registry.join("builtin")
    }
    fn clone_root(&self, clone_id: &str) -> PathBuf {
        self.config.registry.join("clones").join(clone_id)
    }
    /// Record how a clone ended. A finished clone becomes a selected project
    /// with its origin(s), and its chosen definition becomes the project's
    /// selection, which the user may change.
    fn clone_done(
        &mut self,
        clone_id: &str,
        outcome: Result<room::clone::MultiClone>,
    ) -> Result<()> {
        let outcome = outcome.and_then(|clone| {
            ensure!(self.state.projects.len() < 100, "project limit reached");
            let mut source = room::import::Source::register(&clone.tree(), "project")?;
            let origins = clone.origins();
            let first_commit = origins
                .first()
                .map(|o| o.commit.clone())
                .context("finished clone has no repository origin")?;
            if clone.is_single_root() {
                source.origin = origins.first().cloned();
            } else {
                source.origins = origins.clone();
            }
            let key = digest(&serde_json::to_value(&source)?)?;
            self.state.projects.insert(key.clone(), source);
            self.state.selected_project = Some(key.clone());
            let choice = room::definition::choose_auto(
                &self.resolver(&key)?.list(),
                &clone.tree(),
                room::definition::FALLBACK,
            )
            .map(|(choice, _)| choice);
            if let Ok(choice) = &choice {
                self.state.selections.insert(
                    key.clone(),
                    Selection {
                        definition_id: id(&key, &choice.reference)?,
                        reference: choice.reference.clone(),
                    },
                );
            }
            let recorded_origins = if clone.is_single_root() {
                Vec::new()
            } else {
                origins
            };
            Ok((key, first_commit, recorded_origins, choice))
        });
        let c = self
            .state
            .clones
            .get_mut(clone_id)
            .context("clone record missing")?;
        match outcome {
            Ok((key, commit, origins, choice)) => {
                c.state = "ready".into();
                c.project_id = Some(key);
                c.commit = Some(commit);
                c.origins = origins;
                c.choice = Some(match choice {
                    Ok(choice) => serde_json::to_value(choice)?,
                    Err(diagnostic) => json!({"error":diagnostic}),
                });
            }
            Err(e) => {
                c.state = "failed".into();
                c.error = Some(format!("{e:#}").chars().take(4000).collect());
            }
        }
        self.save()
    }
    fn baseline_root(&self, baseline_id: &str) -> PathBuf {
        self.config.registry.join("baselines").join(baseline_id)
    }
    fn baseline_tree(&self, baseline_id: &str) -> PathBuf {
        self.baseline_root(baseline_id).join("tree")
    }
    fn effective_catalog_url(&self) -> Option<String> {
        self.state
            .catalog_url
            .clone()
            .or_else(|| self.config.catalog_url.clone())
    }
    fn global_root(&self) -> Option<PathBuf> {
        self.config.global.clone().or_else(|| {
            Roots::global_directory(
                std::env::var_os("XDG_CONFIG_HOME")
                    .as_deref()
                    .map(Path::new),
                std::env::var_os("HOME").as_deref().map(Path::new),
            )
        })
    }
    fn resolver(&self, project: &str) -> Result<Resolver> {
        let source = self
            .state
            .projects
            .get(project)
            .context("unknown project")?;
        source.open()?;
        Ok(Resolver::new(Roots {
            project: source.path.clone(),
            global: self.global_root(),
            builtin: Some(self.builtin_root()),
        }))
    }
    fn refresh(&mut self) -> Result<()> {
        let mut changed = false;
        for (id, w) in &mut self.state.workspaces {
            if w.job.is_some()
                || matches!(
                    w.phase.as_str(),
                    "prepared" | "failed" | "removed" | "deleted" | "delete_failed"
                )
            {
                continue;
            }
            match room::prepare::status(&self.config.registry.join("workspaces").join(id)) {
                Ok(s) => {
                    let phase = serde_json::to_value(s.phase)?
                        .as_str()
                        .context("invalid phase")?
                        .to_owned();
                    if phase != w.phase || s.generation != w.generation {
                        w.phase = phase;
                        w.generation = s.generation;
                        w.revision += 1;
                        changed = true;
                    }
                }
                Err(e) => {
                    if w.phase != "lost" {
                        w.phase = "lost".into();
                        w.error = Some(format!("Cannot inspect workspace: {e:#}"));
                        w.revision += 1;
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }
    /// One project's definitions (each with its `definition_id`) and the
    /// diagnostics of resolving them. A project that cannot be opened has
    /// no entries and its reason as a diagnostic, as in the view.
    fn definitions(&self, project: &str) -> Result<(Vec<Value>, Vec<Value>)> {
        let mut entries = vec![];
        let mut diagnostics = vec![];
        match self.resolver(project) {
            Ok(r) => {
                let catalog = r.list();
                diagnostics = serde_json::to_value(catalog.diagnostics)?
                    .as_array()
                    .unwrap()
                    .clone();
                for e in catalog.entries {
                    let mut v = serde_json::to_value(&e)?;
                    v["definition_id"] = id(project, &e.reference)?.into();
                    entries.push(v);
                }
            }
            Err(e) => diagnostics.push(json!({"message":format!("{e:#}")})),
        }
        Ok((entries, diagnostics))
    }
    fn view(&self) -> Result<Value> {
        let project = self.state.selected_project.as_deref();
        let projects: Vec<_> = self
            .state
            .projects
            .iter()
            .map(|(id, s)| json!({"project_id":id,"label":s.label,"available":s.open().is_ok()}))
            .collect();
        let (entries, diagnostics) = match project {
            Some(p) => self.definitions(p)?,
            None => (vec![], vec![]),
        };
        let selection = project.and_then(|p| self.state.selections.get(p));
        let missing = selection.is_some_and(|s| {
            !entries
                .iter()
                .any(|e| e["definition_id"] == s.definition_id)
        });
        let visible = |w: &&Workspace| !matches!(w.phase.as_str(), "removed" | "deleted");
        let workspaces:Vec<_>=self.state.workspaces.iter().filter(|(_,w)|Some(w.project_id.as_str())==project && visible(w)).map(|(id,w)|{
            let current=entries.iter().find(|e|e["definition_id"]==w.definition_id);
            let mut v=json!({"workspace_id":id,"definition_id":w.definition_id,"reference":w.reference,"name":w.name,"source_revision":w.source_revision,"phase":w.phase,"revision":w.revision,"generation":w.generation,"error":w.error,"definition_changed":current.is_some_and(|e|e["source_revision"]!=w.source_revision),"definition_missing":current.is_none()});
            if let Some(ms)=self.prepared_ms(id){v["prepared_ms"]=ms.into();}
            w.describe(&mut v);
            v
        }).collect();
        // Every visible copy, in any project. Only the selected project's
        // definitions are resolved, so another project's copy carries no
        // `definition_changed`/`definition_missing`: unknown, not false.
        let copies: Vec<_> = self
            .state
            .workspaces
            .iter()
            .filter(|(_, w)| visible(w))
            .map(|(id, w)| {
                let mut v = json!({"workspace_id":id,"project_id":w.project_id,"project_label":self.state.projects.get(&w.project_id).map(|s| &s.label),"definition_id":w.definition_id,"reference":w.reference,"name":w.name,"source_revision":w.source_revision,"phase":w.phase,"revision":w.revision,"generation":w.generation,"error":w.error,"pending":w.job.is_some()});
                if Some(w.project_id.as_str()) == project {
                    let current = entries.iter().find(|e| e["definition_id"] == w.definition_id);
                    v["definition_changed"] = current.is_some_and(|e| e["source_revision"] != w.source_revision).into();
                    v["definition_missing"] = current.is_none().into();
                }
                if let Some(ms) = self.prepared_ms(id) {
                    v["prepared_ms"] = ms.into();
                }
                w.describe(&mut v);
                v
            })
            .collect();
        // What keeps a copy from starting, in any project: the selected
        // project's view would not show a guest another project runs.
        let active: Vec<_> = self
            .state
            .workspaces
            .iter()
            .filter(|(_, w)| w.active())
            .map(|(id, w)| {
                json!({"workspace_id":id,"project_id":w.project_id,"project_label":self.state.projects.get(&w.project_id).map(|s| &s.label),"name":w.name,"phase":w.phase,"revision":w.revision,"pending":w.job.is_some()})
            })
            .collect();
        Ok(
            json!({"configured":true,"active":active,"catalog_configured":self.effective_catalog_url().is_some(),"catalog_url":self.effective_catalog_url(),"projects":projects,"selected_project":project,"selection":selection,"selection_missing":missing,"entries":entries,"diagnostics":diagnostics,"workspaces":workspaces,"copies":copies,"clones":self.state.clones.iter().map(|(id, c)| c.record(id)).collect::<Vec<_>>(),"offers":self.offers,"runtime":"microvm-workspace","profile":format!("{} / {}", room::platform::host_name(), self.runtime.runtime.backend.name()),"support_profile":room::definition::wire::SUPPORT_PROFILE}),
        )
    }
    /// A preparation's `with`: distinct names the host offers now.
    fn with(&self, p: &Value) -> Result<Vec<String>> {
        let Some(with) = p.get("with") else {
            return Ok(vec![]);
        };
        let names = with.as_array().context("with must be an array of names")?;
        ensure!(
            names.len() <= MAX_WITH,
            "with takes at most {MAX_WITH} names"
        );
        let mut out: Vec<String> = vec![];
        for name in names {
            let name = name.as_str().context("with must be an array of names")?;
            ensure!(
                self.offers.iter().any(|o| o.name == name),
                "this service cannot prepare with {name:?} now"
            );
            ensure!(
                !out.iter().any(|o| o == name),
                "{name:?} is named twice in with"
            );
            out.push(name.to_owned());
        }
        Ok(out)
    }
    fn dispatch(&mut self, r: &rpc::Request) -> Result<Value> {
        self.refresh()?;
        if r.method == "environment.view" {
            exact(&r.params, &[])?;
            return self.view();
        }
        if r.method == "capabilities.get" {
            exact(&r.params, &[])?;
            return Ok(
                json!({"protocol":r.format,"protocols":[FORMAT,LEGACY_FORMAT],"environment_definitions_v1":true,"catalog_configured":self.effective_catalog_url().is_some(),"methods":["environment.view","environment.definitions","source.register","source.unregister","source.clone","project.select","environment.select","environment.prepare","environment.extend","environment.export","catalog.config.set","catalog.list","catalog.versions","catalog.save","workspace.start","workspace.stop","workspace.open","workspace.reconcile","workspace.relayer","workspace.remove","workspace.delete","baseline.capture","baseline.list","baseline.get","baseline.delete","workspace.endpoint"]}),
            );
        }
        if r.method == "environment.definitions" {
            // Any project's definitions, without selecting it: read-only,
            // not journalled.
            exact(&r.params, &["project_id"])?;
            let project = text(&r.params, "project_id")?;
            ensure!(self.state.projects.contains_key(project), "unknown project");
            let (entries, diagnostics) = self.definitions(project)?;
            let selection = self.state.selections.get(project);
            let missing = selection.is_some_and(|s| {
                !entries
                    .iter()
                    .any(|e| e["definition_id"] == s.definition_id)
            });
            return Ok(
                json!({"project_id":project,"selection":selection,"selection_missing":missing,"entries":entries,"diagnostics":diagnostics}),
            );
        }
        if r.method == "baseline.list" {
            exact(&r.params, &[])?;
            let list: Vec<_> = self
                .state
                .baselines
                .iter()
                .map(|(capture, b)| b.record(capture))
                .collect();
            return Ok(json!({"baselines":list}));
        }
        if r.method == "baseline.get" {
            exact(&r.params, &["baseline_id"])?;
            let wanted = text(&r.params, "baseline_id")?;
            let (capture, b) = self
                .state
                .baselines
                .iter()
                .find(|(_, b)| b.state == "ready" && b.baseline_id.as_deref() == Some(wanted))
                .context("unknown baseline")?;
            let mut record = b.record(capture);
            record["tree"] = json!({"source":self.baseline_tree(wanted),"sha256":b.tree_sha256});
            return Ok(record);
        }
        let hash = digest(&json!([r.method, r.params]))?;
        if let Some((old, result)) = self.state.receipts.get(&r.request_id) {
            ensure!(old == &hash, "request identity reused with different input");
            return Ok(result.clone());
        }
        ensure!(
            self.state.receipts.len() < 10000 || r.method == "workspace.stop",
            "request journal full"
        );
        let p = &r.params;
        let result = match r.method.as_str() {
            "source.register" => {
                exact(p, &["path"])?;
                ensure!(self.state.projects.len() < 100, "project limit reached");
                let source =
                    room::import::Source::register(Path::new(text(p, "path")?), "project")?;
                let key = digest(&serde_json::to_value(&source)?)?;
                self.state.projects.insert(key.clone(), source);
                self.state.selected_project = Some(key.clone());
                json!({"project_id":key})
            }
            "source.unregister" => {
                exact(p, &["project_id"])?;
                let key = text(p, "project_id")?;
                ensure!(self.state.projects.contains_key(key), "unknown project");
                // Its copies hold data; the owner deletes them, not this.
                ensure!(
                    !self.state.workspaces.values().any(|w| w.project_id == key
                        && !matches!(w.phase.as_str(), "removed" | "deleted")),
                    "Delete the project's copies before removing it."
                );
                // Only the service's record goes; the project's files stay.
                self.state.projects.remove(key);
                self.state.selections.remove(key);
                if self.state.selected_project.as_deref() == Some(key) {
                    self.state.selected_project = None;
                }
                json!({"project_id":key})
            }
            "source.clone" => {
                let obj = p.as_object().context("expected object parameters")?;
                let parse_allow_hosts = |p: &Value| -> Result<Vec<String>> {
                    match p.get("allow_hosts") {
                        None | Some(Value::Null) => Ok(Vec::new()),
                        Some(Value::Array(items)) => items
                            .iter()
                            .map(|v| {
                                v.as_str()
                                    .map(str::to_owned)
                                    .context("allow_hosts entries must be strings")
                            })
                            .collect(),
                        _ => anyhow::bail!("allow_hosts must be an array of strings"),
                    }
                };
                let (url, reference, repos, allow_hosts) = if obj.contains_key("repos") {
                    ensure!(
                        !obj.contains_key("url")
                            && obj
                                .keys()
                                .all(|k| matches!(k.as_str(), "repos" | "allow_hosts")),
                        "source.clone with repos takes repos and optional allow_hosts"
                    );
                    let allow_hosts = parse_allow_hosts(p)?;
                    let arr = p
                        .get("repos")
                        .and_then(Value::as_array)
                        .context("repos must be an array")?;
                    let mut specs = Vec::with_capacity(arr.len());
                    for item in arr {
                        let entry = item
                            .as_object()
                            .context("each repos entry must be an object")?;
                        ensure!(
                            entry.contains_key("url")
                                && entry
                                    .keys()
                                    .all(|k| matches!(k.as_str(), "url" | "ref" | "path")),
                            "each repos entry takes url and optional ref and path"
                        );
                        let repo_url = text(item, "url")?;
                        let repo_ref = match item.get("ref") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(s)) => Some(s.clone()),
                            _ => anyhow::bail!("ref must be a string"),
                        };
                        let repo_path = match item.get("path") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(s)) => Some(s.clone()),
                            _ => anyhow::bail!("path must be a string"),
                        };
                        specs.push(room::clone::RepoSpec {
                            repository: room::clone::Repository::parse(repo_url)?,
                            reference: repo_ref,
                            path: repo_path,
                        });
                    }
                    let req = room::clone::MultiRequest::new(specs, &allow_hosts)?;
                    let first = &req.repos[0];
                    let saved_repos = if req.is_single_root() {
                        Vec::new()
                    } else {
                        req.repos
                            .iter()
                            .map(|r| CloneRepo {
                                url: r.repository.url(),
                                reference: r.reference.clone(),
                                path: r.path.clone(),
                            })
                            .collect()
                    };
                    (
                        first.repository.url(),
                        first.reference.clone(),
                        saved_repos,
                        req.allow_hosts,
                    )
                } else {
                    ensure!(
                        obj.contains_key("url")
                            && obj
                                .keys()
                                .all(|k| matches!(k.as_str(), "url" | "ref" | "allow_hosts")),
                        "source.clone takes url and optional ref/allow_hosts, or repos"
                    );
                    let reference = match p.get("ref") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(s)) => Some(s.as_str()),
                        _ => anyhow::bail!("ref must be a string"),
                    };
                    let allow_hosts = parse_allow_hosts(p)?;
                    let request = room::clone::Request::new(text(p, "url")?, reference)?
                        .with_allow_hosts(&allow_hosts)?;
                    (
                        request.repository.url(),
                        request.reference,
                        Vec::new(),
                        request.allow_hosts,
                    )
                };
                ensure!(
                    !self.state.clones.values().any(|c| c.state == "cloning"),
                    "another clone is pending"
                );
                ensure!(self.state.projects.len() < 100, "project limit reached");
                ensure!(self.state.clones.len() < 1000, "clone limit reached");
                let key = rpc::nonce()?;
                self.state.clones.insert(
                    key.clone(),
                    Clone {
                        url,
                        reference,
                        repos,
                        allow_hosts,
                        created_ms: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_millis() as u64,
                        state: "cloning".into(),
                        project_id: None,
                        commit: None,
                        origins: Vec::new(),
                        choice: None,
                        error: None,
                    },
                );
                json!({"clone_id":key,"completion":"accepted"})
            }
            "project.select" => {
                exact(p, &["project_id"])?;
                let key = text(p, "project_id")?;
                ensure!(self.state.projects.contains_key(key), "unknown project");
                self.state.selected_project = Some(key.into());
                json!({"project_id":key})
            }
            "environment.select" | "environment.prepare" => {
                let prepare = r.method == "environment.prepare";
                // `with` is optional: a request without it is the one it
                // always was.
                let with = if prepare { self.with(p)? } else { vec![] };
                let mut keys = vec!["project_id", "definition_id"];
                if prepare {
                    keys.push("source_revision");
                    if p.get("with").is_some() {
                        keys.push("with");
                    }
                }
                exact(p, &keys)?;
                let project = text(p, "project_id")?;
                let definition_id = text(p, "definition_id")?;
                let resolver = self.resolver(project)?;
                let entry = resolver
                    .list()
                    .entries
                    .into_iter()
                    .find(|e| id(project, &e.reference).is_ok_and(|id| id == definition_id))
                    .context("Selected definition is missing. Choose another explicitly.")?;
                if !prepare {
                    self.state.selections.insert(
                        project.into(),
                        Selection {
                            definition_id: definition_id.into(),
                            reference: entry.reference,
                        },
                    );
                    json!({"selected":definition_id})
                } else {
                    ensure!(
                        self.state
                            .workspaces
                            .values()
                            .filter(|w| !matches!(w.phase.as_str(), "removed" | "deleted"))
                            .count()
                            < 100,
                        "workspace limit reached"
                    );
                    ensure!(
                        !self.state.workspaces.values().any(|w| w.job.is_some()),
                        "another environment operation is pending"
                    );
                    let resolved = resolver.inspect(&entry.reference)?;
                    ensure!(
                        resolved.source_revision == text(p, "source_revision")?,
                        "Definition changed. Refresh and prepare its current text."
                    );
                    let key = rpc::nonce()?;
                    self.state.workspaces.insert(
                        key.clone(),
                        Workspace {
                            project_id: project.into(),
                            definition_id: definition_id.into(),
                            reference: entry.reference,
                            source_revision: resolved.source_revision.clone(),
                            name: resolved.plan.name.clone(),
                            phase: "preparing".into(),
                            revision: 1,
                            generation: 0,
                            deletion_committed: false,
                            host: Default::default(),
                            error: None,
                            job: Some(Job {
                                action: "prepare".into(),
                                request_id: r.request_id.clone(),
                                runtime_revision: None,
                                definition: Some(resolved),
                                with,
                            }),
                        },
                    );
                    json!({"workspace_id":key,"completion":"accepted"})
                }
            }
            "catalog.config.set" => {
                exact(p, &["catalog_url"])?;
                let next = match &p["catalog_url"] {
                    Value::Null => None,
                    Value::String(s) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            ensure!(
                                room::catalog::allowed_url(trimmed),
                                "catalog_url must use https:// or loopback http://"
                            );
                            Some(trimmed.trim_end_matches('/').to_owned())
                        }
                    }
                    _ => anyhow::bail!("catalog_url must be a string or null"),
                };
                self.state.catalog_url = next.clone();
                json!({"catalog_url": next})
            }
            "environment.extend" => {
                let obj = p.as_object().context("expected object parameters")?;
                for key in obj.keys() {
                    ensure!(
                        matches!(
                            key.as_str(),
                            "project_id"
                                | "base_reference"
                                | "target_id"
                                | "name"
                                | "env_key"
                                | "env_value"
                                | "marker_text"
                        ),
                        "unexpected parameter: {key}"
                    );
                }
                let project = text(p, "project_id")?;
                let base_ref = text(p, "base_reference")?;
                let resolver = self.resolver(project)?;
                let base_resolved = resolver.inspect(base_ref)?;
                let source = self
                    .state
                    .projects
                    .get(project)
                    .context("unknown project")?;
                source.open()?;

                let target_id = p
                    .get("target_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let (dest_file, new_ref) = if let Some(tid) = target_id {
                    ensure!(
                        room::catalog::valid_id(tid),
                        "invalid local extension id: {tid}"
                    );
                    (
                        source
                            .path
                            .join(".devcontainer")
                            .join(tid)
                            .join("devcontainer.json"),
                        format!("project:.devcontainer/{tid}/devcontainer.json"),
                    )
                } else {
                    (
                        source.path.join(".devcontainer/devcontainer.json"),
                        "project:.devcontainer/devcontainer.json".into(),
                    )
                };
                ensure!(
                    fs::symlink_metadata(&dest_file).is_err(),
                    "Refusing to overwrite existing definition at {new_ref}. Choose a new local ID or edit the file explicitly."
                );

                let name = p
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{} (Local)", base_resolved.plan.name));

                let mut doc = serde_json::Map::new();
                doc.insert("name".into(), Value::String(name));
                doc.insert(
                    "customizations".into(),
                    json!({ (room::definition::wire::NAMESPACE): { "version": 1, "extends": [base_ref] } }),
                );
                if let Some(env_key) = p
                    .get("env_key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let env_val = p.get("env_value").and_then(Value::as_str).unwrap_or("");
                    doc.insert("containerEnv".into(), json!({ env_key: env_val }));
                }
                if let Some(marker) = p
                    .get("marker_text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let escaped = marker.replace('\'', "'\\''");
                    doc.insert(
                        "postCreateCommand".into(),
                        Value::String(format!(
                            "printf '%s\\n' '{escaped}' > /workspace/environment-marker.txt"
                        )),
                    );
                }

                let json_bytes = serde_json::to_vec_pretty(&Value::Object(doc))?;
                // Validate syntax & kai-devcontainer/1 rules before writing to project.
                let dest_parent = dest_file.parent().context("missing parent")?;
                fs::create_dir_all(dest_parent)?;
                let staging = files::PartDir::beside(&dest_parent.join("stage"))?;
                let staged_dot = staging.path().join(".devcontainer.json");
                fs::write(&staged_dot, &json_bytes)?;
                let staged_resolver = Resolver::new(Roots {
                    project: staging.path().to_path_buf(),
                    global: self.global_root(),
                    builtin: None,
                });
                staged_resolver.inspect("project:.devcontainer.json")?;
                drop(staging);

                files::write_whole(&dest_file, &json_bytes)?;
                files::sync_dir(dest_parent)?;
                let inspected = resolver.inspect(&new_ref)?;
                let def_id = id(project, &new_ref)?;
                self.state.selections.insert(
                    project.into(),
                    Selection {
                        definition_id: def_id.clone(),
                        reference: new_ref.clone(),
                    },
                );
                json!({"definition_id":def_id,"reference":new_ref,"source_revision":inspected.source_revision})
            }
            "environment.export" => {
                exact(p, &["project_id", "definition_id", "out_path"])?;
                let project = text(p, "project_id")?;
                let definition_id = text(p, "definition_id")?;
                let out_path = Path::new(text(p, "out_path")?);
                ensure!(out_path.is_absolute(), "export path must be absolute");
                let resolver = self.resolver(project)?;
                let entry = resolver
                    .list()
                    .entries
                    .into_iter()
                    .find(|e| id(project, &e.reference).is_ok_and(|id| id == definition_id))
                    .context("Selected definition is missing.")?;
                let receipt = resolver.export(&entry.reference, out_path)?;
                serde_json::to_value(receipt)?
            }
            "workspace.start"
            | "workspace.stop"
            | "workspace.open"
            | "workspace.reconcile"
            | "workspace.remove"
            | "workspace.relayer"
            | "workspace.delete" => {
                let action = r.method.strip_prefix("workspace.").unwrap();
                if action == "delete" {
                    exact(p, &["workspace_id", "expected_revision", "confirm"])?;
                    ensure!(
                        p["confirm"] == true,
                        "Confirm workspace data deletion first"
                    );
                } else {
                    exact(p, &["workspace_id", "expected_revision"])?;
                }
                let key = text(p, "workspace_id")?;
                let w = self
                    .state
                    .workspaces
                    .get(key)
                    .context("unknown workspace")?;
                ensure!(
                    p["expected_revision"].as_u64() == Some(w.revision),
                    "Workspace changed. Refresh before acting."
                );
                ensure!(
                    w.job.is_none(),
                    "Workspace operation is pending; wait for its outcome."
                );
                ensure!(
                    match action {
                        "start" => matches!(w.phase.as_str(), "prepared" | "stopped"),
                        "stop" | "open" => w.phase == "ready",
                        "reconcile" => w.phase == "lost",
                        "remove" => w.phase == "failed",
                        "relayer" => matches!(w.phase.as_str(), "prepared" | "stopped"),
                        "delete" => {
                            matches!(w.phase.as_str(), "prepared" | "stopped" | "delete_failed")
                        }
                        _ => false,
                    },
                    "Action is unavailable in this workspace state"
                );
                if action == "start" {
                    ensure!(
                        !self.state.workspaces.values().any(Workspace::active),
                        "Stop the active environment before starting another."
                    );
                }
                // A copy never started has no workspace yet; one whose first
                // start made it and then ended is deleted through it.
                let never_started = w.phase == "prepared"
                    && !room::prepare::workspace(&self.root(key))?
                        .join("workspace.json")
                        .exists();
                let runtime_revision = if action == "remove"
                    || action == "relayer"
                    || w.deletion_committed
                    || (w.phase == "prepared" && (action != "delete" || never_started))
                {
                    None
                } else {
                    Some(room::prepare::status(&self.root(key))?.revision)
                };
                let w = self.state.workspaces.get_mut(key).unwrap();
                w.job = if action == "remove" {
                    None
                } else {
                    Some(Job {
                        action: action.into(),
                        request_id: r.request_id.clone(),
                        runtime_revision,
                        definition: None,
                        with: vec![],
                    })
                };
                w.error = None;
                w.revision += 1;
                if action != "open" {
                    w.phase = match action {
                        "start" => "starting",
                        "stop" => "stopping",
                        "remove" => "removed",
                        "delete" => "deleting",
                        "relayer" => "relayering",
                        _ => "reconciling",
                    }
                    .into();
                }
                json!({"workspace_id":key,"completion":"accepted"})
            }
            "baseline.capture" => {
                exact(p, &["workspace_id", "expected_revision"])?;
                let key = text(p, "workspace_id")?;
                let w = self
                    .state
                    .workspaces
                    .get(key)
                    .context("unknown workspace")?;
                ensure!(
                    p["expected_revision"].as_u64() == Some(w.revision),
                    "Workspace changed. Refresh before acting."
                );
                ensure!(
                    w.job.is_none(),
                    "busy: a workspace operation is pending; wait for its outcome."
                );
                ensure!(
                    !matches!(w.phase.as_str(), "starting" | "ready" | "stopping"),
                    "busy: the workspace is running; stop it before capturing a baseline."
                );
                ensure!(
                    w.phase == "stopped",
                    "Action is unavailable in this workspace state"
                );
                ensure!(self.state.baselines.len() < 1000, "baseline limit reached");
                let runtime_revision = Some(room::prepare::status(&self.root(key))?.revision);
                let created_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                let baseline = Baseline {
                    workspace_id: key.into(),
                    definition_id: w.definition_id.clone(),
                    source_revision: w.source_revision.clone(),
                    created_ms,
                    state: "capturing".into(),
                    baseline_id: None,
                    head_sha256: None,
                    tree_sha256: None,
                    error: None,
                };
                let w = self.state.workspaces.get_mut(key).unwrap();
                w.job = Some(Job {
                    action: "capture".into(),
                    request_id: r.request_id.clone(),
                    runtime_revision,
                    definition: None,
                    with: vec![],
                });
                w.error = None;
                w.revision += 1;
                w.phase = "capturing".into();
                self.state.baselines.insert(r.request_id.clone(), baseline);
                json!({"workspace_id":key,"capture_id":r.request_id,"completion":"accepted"})
            }
            "baseline.delete" => {
                exact(p, &["baseline_id", "confirm"])?;
                ensure!(p["confirm"] == true, "Confirm baseline deletion first");
                let wanted = text(p, "baseline_id")?.to_owned();
                ensure!(
                    self.state
                        .baselines
                        .values()
                        .any(|b| b.state == "ready" && b.baseline_id.as_deref() == Some(&wanted)),
                    "unknown baseline"
                );
                remove_workspace_data(&self.baseline_root(&wanted))?;
                self.state
                    .baselines
                    .retain(|_, b| b.baseline_id.as_deref() != Some(&wanted));
                json!({"baseline_id":wanted,"deleted":true})
            }
            _ => anyhow::bail!("unknown environment method"),
        };
        self.state
            .receipts
            .insert(r.request_id.clone(), (hash, result.clone()));
        self.save()?;
        Ok(result)
    }
}
/// The phase of a copy no operation holds: its workspace's, or `prepared`
/// while it has none.
fn settle(w: &mut Workspace, root: &Path) {
    let made = room::prepare::workspace(root)
        .map(|d| d.join("workspace.json").exists())
        .unwrap_or(false);
    if !made {
        w.phase = "prepared".into();
        return;
    }
    match room::prepare::status(root) {
        Ok(s) => {
            w.phase = serde_json::to_value(s.phase)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "lost".into());
            w.generation = s.generation;
        }
        Err(_) => w.phase = "lost".into(),
    }
}
/// How a copy's running machine is listed (`microvm::machines`): room's
/// workspace `id`, labelled with its project and its name.
fn workspace_owner(id: &str, project: &str, name: &str) -> microvm::spec::Owner {
    microvm::spec::Owner::new("room", "workspace", id).labelled(&format!("{project} / {name}"))
}
fn remove_workspace_data(root: &Path) -> Result<()> {
    match fs::symlink_metadata(root) {
        Ok(_) => {
            rpc::private_directory(root)?;
            fs::remove_dir_all(root).context("Could not remove workspace data; retry deletion")?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    File::open(root.parent().context("missing workspace registry")?)?.sync_all()?;
    Ok(())
}
struct Service {
    store: Mutex<Store>,
    running: Mutex<BTreeSet<String>>,
    /// Serializes `catalog.save` across its unlocked network download so
    /// overlapping identical replays wait for and receive the recorded receipt.
    catalog_save: Mutex<()>,
    runtime: tokio::runtime::Handle,
    host: Box<dyn Host>,
}
impl Service {
    /// Start a copy with the egress granted now (D17): the runtime file is
    /// read again for it, so a grant made since the copy was prepared, or
    /// since the service started, reaches this start.
    async fn start(
        &self,
        root: &Path,
        request: &Request,
        owner: &microvm::spec::Owner,
    ) -> Result<microvm::workspace::Receipt> {
        let config = self.store.lock().unwrap().current_runtime()?;
        let egress = self.host.egress(&config)?;
        self.host.start(root, request, egress.as_ref(), owner).await
    }
    /// Finish or roll back the relayers a restart interrupted, by what the
    /// copy's workspace committed (`room::prepare::relayer::recover`); one
    /// rolled back keeps the copy's earlier layers and says so.
    fn recover_relayers(&self) -> Result<()> {
        let mut store = self.store.lock().unwrap();
        let ids: Vec<String> = store.state.workspaces.keys().cloned().collect();
        let mut changed = false;
        for id in ids {
            let root = store.root(&id);
            let w = &store.state.workspaces[&id];
            let interrupted = w.job.as_ref().is_some_and(|j| j.action == "relayer");
            if !interrupted && !root.join(room::prepare::relayer::NEXT).exists() {
                continue;
            }
            let outcome = room::prepare::relayer::recover(&root);
            let described = match &outcome {
                Ok(room::prepare::relayer::Recovered::Finished(_)) => self.host.describe(&root),
                _ => None,
            };
            let w = store.state.workspaces.get_mut(&id).unwrap();
            if interrupted {
                w.job = None;
                settle(w, &root);
            }
            w.error = match outcome {
                Ok(room::prepare::relayer::Recovered::Finished(_)) => None,
                Ok(_) if interrupted => Some(
                    "New layers were interrupted; the copy keeps its earlier ones. Try again."
                        .into(),
                ),
                Ok(_) => w.error.take(),
                Err(e) => Some(
                    format!("Cannot recover new layers: {e:#}")
                        .chars()
                        .take(4000)
                        .collect(),
                ),
            };
            if described.is_some() {
                w.host = described;
            }
            w.revision += 1;
            changed = true;
        }
        if changed {
            store.save()?;
        }
        Ok(())
    }
    /// Ask the host again about every copy at rest ([`Host::describe`]),
    /// once when the service starts: a copy prepared before the host
    /// described copies, or described in an earlier form, then shows what
    /// the host says now. A copy the host cannot read keeps what it had;
    /// the registry is saved once, and only when something changed.
    fn describe_all(&self) -> Result<()> {
        let roots: Vec<(String, PathBuf)> = {
            let store = self.store.lock().unwrap();
            store
                .state
                .workspaces
                .iter()
                .filter(|(_, w)| {
                    w.job.is_none() && !matches!(w.phase.as_str(), "removed" | "deleted")
                })
                .map(|(id, _)| (id.clone(), store.root(id)))
                .collect()
        };
        let described: Vec<_> = roots
            .into_iter()
            .filter_map(|(id, root)| Some((id, self.host.describe(&root)?)))
            .collect();
        let mut store = self.store.lock().unwrap();
        let mut changed = false;
        for (id, host) in described {
            let Some(w) = store.state.workspaces.get_mut(&id) else {
                continue;
            };
            if w.job.is_none() && w.host.as_ref() != Some(&host) {
                w.host = Some(host);
                w.revision += 1;
                changed = true;
            }
        }
        if changed {
            store.save()?;
        }
        Ok(())
    }
    fn delete(&self, id: &str, root: &Path, job: &Job) -> Result<()> {
        // Persist the runtime tombstone before removing its metadata. A restart
        // may then resume partial directory removal without needing that metadata.
        let committed = self.store.lock().unwrap().state.workspaces[id].deletion_committed;
        if !committed && job.runtime_revision.is_none() {
            // Prepared and never started: there is no workspace whose
            // tombstone could say no owner starts again, and none can,
            // since no start is accepted while this job is pending.
            ensure!(
                !room::prepare::workspace(root)?
                    .join("workspace.json")
                    .exists(),
                "Workspace was started since deletion was requested; retry deletion"
            );
        } else if !committed {
            let request = Request {
                id: job.request_id.clone(),
                expected_revision: job.runtime_revision.context("missing deletion revision")?,
            };
            let result = microvm::workspace::delete(&room::prepare::workspace(root)?, &request);
            // Runtime cleanup can fail after publishing a successful tombstone.
            // Its matching receipt still proves that no owner can start again.
            let snapshot = room::prepare::status(root)?;
            ensure!(
                snapshot.phase == microvm::workspace::Phase::Deleted
                    && snapshot
                        .receipts
                        .get(&request.id)
                        .is_some_and(|r| r.action == "delete"
                            && r.request == request
                            && r.error.is_none()),
                "Workspace deletion was not committed: {:?}",
                result.err()
            );
        }
        if !committed {
            let mut store = self.store.lock().unwrap();
            store
                .state
                .workspaces
                .get_mut(id)
                .unwrap()
                .deletion_committed = true;
            store.save()?;
        }
        remove_workspace_data(root)
    }
    /// Freeze a capture's tree into the baseline store under its id and
    /// record it ready. The same head and tree give the same id; a copy that
    /// exists already is kept and checked, never rewritten.
    fn keep_baseline(
        &self,
        workspace_id: &str,
        capture_id: &str,
        receipt: &microvm::workspace::Receipt,
    ) -> Result<()> {
        let tree = receipt.tree.as_ref().context("capture returned no tree")?;
        let head = receipt.head.clone().context("capture returned no head")?;
        let registry = self.store.lock().unwrap().config.registry.join("baselines");
        private_dir(&registry)?;
        let staging = registry.join(format!(".{capture_id}.part"));
        remove_workspace_data(&staging)?;
        private_dir(&staging)?;
        let frozen = tree.freeze(&staging.join("tree"))?;
        let frozen = microvm::tree::identify(&frozen.source)?;
        let id = baseline_id(workspace_id, &head, &frozen.sha256)?;
        let target = registry.join(&id);
        if target.exists() {
            remove_workspace_data(&staging)?;
            let kept = microvm::tree::identify(&target.join("tree"))?;
            ensure!(kept.sha256 == frozen.sha256, "baseline store changed");
        } else {
            fs::rename(&staging, &target)?;
            File::open(&registry)?.sync_all()?;
        }
        let mut store = self.store.lock().unwrap();
        let b = store
            .state
            .baselines
            .get_mut(capture_id)
            .context("capture record missing")?;
        b.state = "ready".into();
        b.baseline_id = Some(id);
        b.head_sha256 = Some(head);
        b.tree_sha256 = Some(frozen.sha256);
        b.error = None;
        store.save()
    }
    fn jobs(self: &Arc<Self>) {
        let store = self.store.lock().unwrap();
        let mut running = self.running.lock().unwrap();
        for (id, c) in &store.state.clones {
            if c.state != "cloning" || !running.insert(format!("clone:{id}")) {
                continue;
            }
            let service = Arc::clone(self);
            let id = id.clone();
            let destination = store.clone_root(&id);
            let images = store.config.registry.join("images");
            let runtime = store.runtime.runtime.clone();
            let request = if c.repos.is_empty() {
                room::clone::Repository::parse(&c.url).and_then(|repository| {
                    room::clone::MultiRequest::new(
                        vec![room::clone::RepoSpec {
                            repository,
                            reference: c.reference.clone(),
                            path: None,
                        }],
                        &c.allow_hosts,
                    )
                })
            } else {
                c.repos
                    .iter()
                    .map(|r| {
                        Ok(room::clone::RepoSpec {
                            repository: room::clone::Repository::parse(&r.url)?,
                            reference: r.reference.clone(),
                            path: r.path.clone(),
                        })
                    })
                    .collect::<Result<Vec<_>>>()
                    .and_then(|specs| room::clone::MultiRequest::new(specs, &c.allow_hosts))
            };
            std::thread::spawn(move || {
                let outcome = service.runtime.block_on(async {
                    let request = request?;
                    let backend = runtime.setup.backend(runtime.backend).await?;
                    if let Some(parent) = destination.parent() {
                        private_dir(parent)?;
                    }
                    let mksquashfs = runtime.setup.mksquashfs_program();
                    room::clone::clone_multi_with(
                        &backend,
                        &mksquashfs,
                        &images,
                        &request,
                        &destination,
                    )
                    .await
                });
                let mut store = service.store.lock().unwrap();
                // Fail closed on durable completion failure: never accept more operations.
                if store.clone_done(&id, outcome).is_err() {
                    std::process::exit(1);
                }
                service
                    .running
                    .lock()
                    .unwrap()
                    .remove(&format!("clone:{id}"));
            });
        }
        for (id, w) in &store.state.workspaces {
            if let Some(job) = w.job.clone() {
                if !running.insert(id.clone()) {
                    continue;
                }
                let service = Arc::clone(self);
                let id = id.clone();
                let root = store.root(&id);
                let source = store.state.projects[&w.project_id].clone();
                let owner = workspace_owner(&id, &source.label, &w.name);
                let config = store.runtime.clone();
                std::thread::spawn(move || {
                    let outcome = service.runtime.block_on(async {
                        if job.action == "prepare" {
                            source.open()?;
                            service
                                .host
                                .prepare_with_origins(
                                    job.definition
                                        .clone()
                                        .context("missing captured definition")?,
                                    &source.path,
                                    source.origin.as_ref(),
                                    &source.origins,
                                    config,
                                    &root,
                                    &job.with,
                                )
                                .await?;
                            return Ok::<_, anyhow::Error>(());
                        }
                        if job.action == "delete" {
                            return service.delete(&id, &root, &job);
                        }
                        if job.action == "relayer" {
                            let prepared = room::prepare::load(&root)?;
                            let current = service.store.lock().unwrap().current_runtime()?;
                            return service
                                .host
                                .relayer(&prepared, current, &root, &job.request_id)
                                .await;
                        }
                        if job.action == "open" {
                            service.host.open(&root).await?;
                            return Ok(());
                        }
                        if job.action == "start" {
                            room::prepare::initialize(&root).await?;
                        }
                        let snapshot = room::prepare::status(&root)?;
                        let revision = job
                            .runtime_revision
                            .or_else(|| {
                                snapshot
                                    .receipts
                                    .get(&job.request_id)
                                    .map(|r| r.request.expected_revision)
                            })
                            .or_else(|| {
                                snapshot
                                    .pending
                                    .get(&job.request_id)
                                    .map(|r| r.request.expected_revision)
                            })
                            .unwrap_or(snapshot.revision);
                        let request = Request {
                            id: job.request_id.clone(),
                            expected_revision: revision,
                        };
                        if job.action == "capture" {
                            let receipt = room::prepare::capture(&root, &request).await?;
                            room::prepare::succeeded(&receipt)?;
                            return service.keep_baseline(&id, &job.request_id, &receipt);
                        }
                        let receipt = match job.action.as_str() {
                            "start" => service.start(&root, &request, &owner).await?,
                            "stop" => room::prepare::stop(&root, &request).await?,
                            "reconcile" => room::prepare::reconcile(&root, &request)?,
                            _ => anyhow::bail!("unknown operation"),
                        };
                        room::prepare::succeeded(&receipt)
                    });
                    // What the host says about a copy it prepared, asked
                    // before the store is locked.
                    let described = if matches!(job.action.as_str(), "prepare" | "relayer")
                        && outcome.is_ok()
                    {
                        service.host.describe(&root)
                    } else {
                        None
                    };
                    let mut store = service.store.lock().unwrap();
                    let w = store.state.workspaces.get_mut(&id).unwrap();
                    w.job = None;
                    w.revision += 1;
                    w.error = outcome
                        .as_ref()
                        .err()
                        .map(|e| format!("{e:#}").chars().take(4000).collect());
                    if job.action == "delete" {
                        w.phase = if outcome.is_ok() {
                            "deleted"
                        } else {
                            "delete_failed"
                        }
                        .into();
                    } else if job.action == "relayer" {
                        if outcome.is_ok() {
                            w.host = described;
                        }
                        settle(w, &root);
                    } else if job.action == "prepare" {
                        w.host = described;
                        w.phase = if outcome.is_ok() {
                            "prepared"
                        } else {
                            "failed"
                        }
                        .into();
                    } else {
                        match room::prepare::status(&root) {
                            Ok(s) => {
                                w.phase = serde_json::to_value(s.phase)
                                    .unwrap()
                                    .as_str()
                                    .unwrap()
                                    .into();
                                w.generation = s.generation;
                            }
                            Err(_) => w.phase = "lost".into(),
                        }
                    }
                    if job.action == "capture"
                        && let Err(e) = &outcome
                        && let Some(b) = store.state.baselines.get_mut(&job.request_id)
                    {
                        b.state = "failed".into();
                        b.error = Some(format!("{e:#}").chars().take(4000).collect());
                    }
                    // Fail closed on durable completion failure: never accept more operations.
                    if store.save().is_err() {
                        std::process::exit(1);
                    }
                    service.running.lock().unwrap().remove(&id);
                });
            }
        }
    }
}
/// Serve the same-UID bounded desktop RPC, independently of the native window.
/// No network listener, model request or legacy workspace backend is used.
pub fn serve(config: Config, runtime: tokio::runtime::Handle, host: Box<dyn Host>) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let store = Store::open_checked(config.clone(), &|c| host.check(c))?;
    private_dir(&config.runtime_dir)?;
    let _lease = lock(&config.runtime_dir.join("service.lock"))?;
    let socket = rpc::control_socket(&config.runtime_dir)?;
    if let Ok(m) = fs::symlink_metadata(&socket) {
        ensure!(
            m.file_type().is_socket()
                && m.uid() == unsafe { libc::geteuid() }
                && m.mode() & 0o777 == 0o600,
            "unsafe existing environment socket"
        );
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let service = Arc::new(Service {
        store: Mutex::new(store),
        running: Mutex::new(BTreeSet::new()),
        catalog_save: Mutex::new(()),
        runtime,
        host,
    });
    service.recover_relayers()?;
    service.describe_all()?;
    let clients = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    struct Active(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for Active {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    loop {
        service.jobs();
        match listener.accept() {
            Ok((stream, _)) => {
                use std::sync::atomic::Ordering;
                if clients.load(Ordering::SeqCst) >= 32 {
                    continue;
                }
                clients.fetch_add(1, Ordering::SeqCst);
                let service = Arc::clone(&service);
                let active = Active(Arc::clone(&clients));
                std::thread::spawn(move || {
                    let _active = active;
                    let _ = connection(stream, &service);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(e) => return Err(e.into()),
        }
    }
}
/// A request envelope under the protocol's name or its first name.
fn parse_request(frame: Value) -> std::io::Result<rpc::Request> {
    rpc::request_for(frame.clone(), FORMAT).or_else(|_| rpc::request_for(frame, LEGACY_FORMAT))
}
/// Whole-frame read budget for one incoming control request.
const FRAME_BUDGET: Duration = Duration::from_secs(5);
/// Stream adapter enforcing one cumulative deadline across every `read(2)` of a
/// frame, so a trickling peer cannot hold a connection slot indefinitely.
struct Deadline<'a> {
    stream: &'a UnixStream,
    end: std::time::Instant,
}
impl std::io::Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self
            .end
            .checked_duration_since(std::time::Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "request frame exceeded deadline",
                )
            })?;
        self.stream.set_read_timeout(Some(left))?;
        let mut stream = self.stream;
        std::io::Read::read(&mut stream, buf)
    }
}
fn connection(mut stream: UnixStream, service: &Service) -> Result<()> {
    // The listener does not block, and on macOS a connection takes that
    // from its listener (on Linux it never does): without this the read
    // below would not wait for a request that is still on its way.
    stream.set_nonblocking(false)?;
    rpc::peer(&stream)?;
    stream.set_write_timeout(Some(Duration::from_secs(20)))?;
    let frame = rpc::read_frame(&mut Deadline {
        stream: &stream,
        end: std::time::Instant::now() + FRAME_BUDGET,
    })?;
    let r = parse_request(frame)?;
    let outcome = service.handle_request(&r);
    let response = match outcome {
        Ok(result) => {
            json!({"format":r.format,"request_id":r.request_id,"method":r.method,"ok":true,"result":result})
        }
        Err(e) => {
            json!({"format":r.format,"request_id":r.request_id,"method":r.method,"ok":false,"error":{"code":"environment_error","message":format!("{e:#}"),"retry":"inspect_first"}})
        }
    };
    rpc::write_frame(&mut stream, &response)?;
    Ok(())
}

impl Service {
    fn handle_request(&self, r: &rpc::Request) -> Result<Value> {
        match r.method.as_str() {
            "workspace.endpoint" => {
                let root = {
                    let mut store = self.store.lock().unwrap();
                    store.refresh()?;
                    exact(&r.params, &["workspace_id"])?;
                    let key = text(&r.params, "workspace_id")?;
                    let w = store
                        .state
                        .workspaces
                        .get(key)
                        .context("unknown workspace")?;
                    ensure!(
                        w.phase == "ready" && w.job.is_none(),
                        "Action is unavailable in this workspace state"
                    );
                    store.root(key)
                };
                Ok(serde_json::to_value(self.host.connection(&root)?)?)
            }
            "catalog.list" => {
                let obj = r.params.as_object().context("expected object")?;
                ensure!(
                    obj.keys()
                        .all(|k| matches!(k.as_str(), "q" | "limit" | "cursor")),
                    "unexpected parameters"
                );
                let url = {
                    let store = self.store.lock().unwrap();
                    store.effective_catalog_url()
                };
                let Some(url) = url else {
                    return Ok(json!({"configured":false,"items":[]}));
                };
                let q = r.params.get("q").and_then(Value::as_str).map(str::to_owned);
                let limit = r
                    .params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| n as u32);
                let cursor = r
                    .params
                    .get("cursor")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let list = self.runtime.block_on(async move {
                    let client = room::catalog::CatalogClient::new(&url)?;
                    client.list(q.as_deref(), limit, cursor.as_deref()).await
                })?;
                let mut v = serde_json::to_value(list)?;
                v["configured"] = Value::Bool(true);
                Ok(v)
            }
            "catalog.versions" => {
                exact(&r.params, &["publisher", "name"])?;
                let publisher = text(&r.params, "publisher")?.to_owned();
                let name = text(&r.params, "name")?.to_owned();
                let url = {
                    let store = self.store.lock().unwrap();
                    store
                        .effective_catalog_url()
                        .context("Catalog URL is not configured")?
                };
                let pkg = self.runtime.block_on(async move {
                    let client = room::catalog::CatalogClient::new(&url)?;
                    client.package(&publisher, &name).await
                })?;
                Ok(serde_json::to_value(pkg)?)
            }
            "catalog.save" => {
                let _saving = self.catalog_save.lock().unwrap_or_else(|e| e.into_inner());
                let obj = r.params.as_object().context("expected object")?;
                for key in obj.keys() {
                    ensure!(
                        matches!(
                            key.as_str(),
                            "publisher" | "name" | "version" | "scope" | "target_id" | "project_id"
                        ),
                        "unexpected parameter: {key}"
                    );
                }
                let publisher = text(&r.params, "publisher")?.to_owned();
                let name = text(&r.params, "name")?.to_owned();
                let version = text(&r.params, "version")?.to_owned();
                let scope = text(&r.params, "scope")?.to_owned();
                let target_id = r
                    .params
                    .get("target_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let project_id = r
                    .params
                    .get("project_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);

                let hash = digest(&json!([r.method, r.params]))?;
                let (url, destination, scoped_ref) = {
                    let store = self.store.lock().unwrap();
                    if let Some((old, result)) = store.state.receipts.get(&r.request_id) {
                        ensure!(old == &hash, "request identity reused with different input");
                        return Ok(result.clone());
                    }
                    ensure!(store.state.receipts.len() < 10000, "request journal full");
                    if let Some(pid) = project_id.as_deref() {
                        ensure!(store.state.projects.contains_key(pid), "unknown project");
                    }
                    let url = store
                        .effective_catalog_url()
                        .context("Catalog URL is not configured")?;
                    let (destination, scoped_ref) = match scope.as_str() {
                        "global" => {
                            let tid = target_id
                                .as_deref()
                                .context("target_id is required for global save")?;
                            ensure!(
                                room::catalog::valid_id(tid),
                                "invalid global environment id: {tid}"
                            );
                            let root = store
                                .global_root()
                                .context("no global environment directory configured")?;
                            (root.join(tid), format!("global:{tid}"))
                        }
                        "project" => {
                            let pid = project_id
                                .as_deref()
                                .context("project_id is required for project save")?;
                            let source =
                                store.state.projects.get(pid).context("unknown project")?;
                            source.open()?;
                            if let Some(tid) = target_id.as_deref() {
                                ensure!(
                                    room::catalog::valid_id(tid),
                                    "invalid project environment id: {tid}"
                                );
                                (
                                    source.path.join(".devcontainer").join(tid),
                                    format!("project:.devcontainer/{tid}/devcontainer.json"),
                                )
                            } else {
                                (
                                    source.path.join(".devcontainer"),
                                    "project:.devcontainer/devcontainer.json".into(),
                                )
                            }
                        }
                        _ => anyhow::bail!("scope must be 'global' or 'project'"),
                    };
                    (url, destination, scoped_ref)
                };

                let receipt = self.runtime.block_on(async move {
                    let client = room::catalog::CatalogClient::new(&url)?;
                    client.save(&publisher, &name, &version, &destination).await
                })?;

                let mut result = serde_json::to_value(&receipt)?;
                result["reference"] = Value::String(scoped_ref.clone());
                let mut store = self.store.lock().unwrap();
                // Re-check project registration in case source.unregister ran
                // while the catalog files were downloading.
                if let Some(pid) = project_id
                    .as_deref()
                    .filter(|pid| store.state.projects.contains_key(*pid))
                    && let Ok(def_id) = id(pid, &scoped_ref)
                {
                    result["definition_id"] = Value::String(def_id.clone());
                    store.state.selections.insert(
                        pid.to_owned(),
                        Selection {
                            definition_id: def_id,
                            reference: scoped_ref,
                        },
                    );
                }
                store
                    .state
                    .receipts
                    .insert(r.request_id.clone(), (hash, result.clone()));
                store.save()?;
                Ok(result)
            }
            _ => {
                let mut store = self.store.lock().unwrap();
                store.offers = self.host.offers(&store.runtime);
                store.dispatch(r)
            }
        }
    }
}

#[cfg(test)]
mod compat;
mod files;
#[cfg(test)]
mod tests {
    use super::*;

    /// A lease is released when dropped even while a copy of its file is
    /// open elsewhere, as a forked child holds one until its exec.
    #[test]
    fn a_dropped_lease_is_released_while_a_copy_of_its_file_is_open() {
        let dir = room::test_dir();
        let path = dir.path().join("service.lock");
        let lease = lock(&path).unwrap();
        let copy = lease.0.try_clone().unwrap();
        assert!(
            lock(&path)
                .unwrap_err()
                .to_string()
                .contains("already running")
        );
        drop(lease);
        let again = lock(&path).unwrap();
        drop(copy);
        drop(again);
    }

    /// A host for tests that never prepare, start or open.
    pub(crate) struct Unused;
    impl Host for Unused {
        fn check(&self, _: &room::prepare::Config) -> Result<()> {
            Ok(())
        }
        fn prepare<'a>(
            &'a self,
            _: Resolved,
            _: &'a Path,
            _: Option<&'a room::import::Origin>,
            _: room::prepare::Config,
            _: &'a Path,
        ) -> HostFuture<'a, ()> {
            Box::pin(async { anyhow::bail!("unused") })
        }
        fn start<'a>(
            &'a self,
            _: &'a Path,
            _: &'a Request,
            _: Option<&'a microvm::spec::Egress>,
            _: &'a microvm::spec::Owner,
        ) -> HostFuture<'a, microvm::workspace::Receipt> {
            Box::pin(async { anyhow::bail!("unused") })
        }
        fn open<'a>(&'a self, _: &'a Path) -> HostFuture<'a, ()> {
            Box::pin(async { anyhow::bail!("unused") })
        }
        fn connection(&self, _: &Path) -> Result<room::prepare::Connection> {
            anyhow::bail!("unused")
        }
    }
    fn fixture() -> (tempfile::TempDir, Store, String) {
        let dir = room::test_dir();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::create_dir(project.join(".devcontainer")).unwrap();
        let global = dir.path().join("global");
        fs::create_dir(&global).unwrap();
        fs::create_dir(global.join("base")).unwrap();
        let image = format!("sample@sha256:{}", "a".repeat(64));
        fs::write(
            global.join("base/devcontainer.json"),
            json!({"name":"Same name","image":image}).to_string(),
        )
        .unwrap();
        fs::write(project.join(".devcontainer/devcontainer.json"),r#"{"name":"Same name","customizations":{"kai":{"version":1,"extends":["global:base"]}}}"#).unwrap();
        fs::create_dir(project.join(".devcontainer/broken")).unwrap();
        fs::write(
            project.join(".devcontainer/broken/devcontainer.json"),
            "{broken",
        )
        .unwrap();
        let pin = json!({"path":"/unused","sha256":"a".repeat(64)});
        let runtime = json!({"runtime":{"backend":"libkrun","setup":{"format":"microvm-setup/1"}},"machine":{"cpus":1,"memory_mib":2048},"session_ms":300000,"ide_bundle":pin,"editor_commit":"a".repeat(40),"code":pin,"ssh":pin,"keygen":pin,"extension":{"source":"/unused","sha256":"a".repeat(64)}});
        let config = Config {
            registry: dir.path().join("registry"),
            runtime_dir: dir.path().join("socket"),
            runtime_config: dir.path().join("runtime.json"),
            global: Some(global),
            catalog_url: None,
        };
        rpc::persist(&config.runtime_config, &runtime).unwrap();
        let mut store = Store::open(config).unwrap();
        let result = store
            .dispatch(&request("source.register", json!({"path":project})))
            .unwrap();
        (dir, store, result["project_id"].as_str().unwrap().into())
    }
    fn request(method: &str, params: Value) -> rpc::Request {
        rpc::Request {
            format: FORMAT.into(),
            request_id: rpc::nonce().unwrap(),
            method: method.into(),
            params,
        }
    }
    #[test]
    fn definitions_of_any_project_without_selecting_it() {
        let (dir, mut s, p) = fixture();
        let local = id(&p, "project:.devcontainer/devcontainer.json").unwrap();
        s.dispatch(&request(
            "environment.select",
            json!({"project_id":p,"definition_id":local}),
        ))
        .unwrap();
        let selected = s.view().unwrap();
        // A second project, now the selected one.
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        let q = s
            .dispatch(&request("source.register", json!({"path":other})))
            .unwrap()["project_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let receipts = s.state.receipts.len();
        let answer = s
            .dispatch(&request("environment.definitions", json!({"project_id":p})))
            .unwrap();
        // The first project's, as its view showed them, while the other
        // stays selected and nothing is journalled.
        assert_eq!(answer["project_id"], p.as_str());
        assert_eq!(answer["entries"], selected["entries"]);
        assert_eq!(answer["selection"], selected["selection"]);
        assert_eq!(answer["selection_missing"], false);
        assert_eq!(answer["diagnostics"], selected["diagnostics"]);
        assert_eq!(s.view().unwrap()["selected_project"], q.as_str());
        assert_eq!(s.state.receipts.len(), receipts);
        // The other project has room's built-in definition and no selection.
        let fresh = s
            .dispatch(&request("environment.definitions", json!({"project_id":q})))
            .unwrap();
        assert!(fresh["selection"].is_null());
        assert!(
            fresh["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["reference"] == "builtin:default")
        );
        assert!(
            s.dispatch(&request(
                "environment.definitions",
                json!({"project_id":"nope"})
            ))
            .is_err()
        );
        assert!(
            s.dispatch(&request("environment.definitions", json!({})))
                .is_err()
        );
        assert!(
            s.dispatch(&request(
                "environment.definitions",
                json!({"project_id":p,"extra":1})
            ))
            .is_err()
        );
        // A project that cannot be opened has no entries and says why.
        fs::remove_dir_all(&other).unwrap();
        let gone = s
            .dispatch(&request("environment.definitions", json!({"project_id":q})))
            .unwrap();
        assert!(gone["entries"].as_array().unwrap().is_empty());
        assert_eq!(gone["diagnostics"].as_array().unwrap().len(), 1);
    }
    #[test]
    fn selection_survives_restart_and_missing_definition_without_fallback() {
        let (dir, mut s, p) = fixture();
        let view = s.view().unwrap();
        // The project's two, the global one and room's built-in fallback.
        assert_eq!(view["entries"].as_array().unwrap().len(), 4);
        assert!(
            view["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["status"] == "invalid")
        );
        let local = id(&p, "project:.devcontainer/devcontainer.json").unwrap();
        s.dispatch(&request(
            "environment.select",
            json!({"project_id":p,"definition_id":local}),
        ))
        .unwrap();
        let config = s.config.clone();
        drop(s);
        let s = Store::open(config).unwrap();
        assert_eq!(s.view().unwrap()["selection"]["definition_id"], local);
        fs::remove_file(dir.path().join("project/.devcontainer/devcontainer.json")).unwrap();
        let view = s.view().unwrap();
        assert_eq!(view["selection_missing"], true);
        assert_eq!(view["selection"]["definition_id"], local);
        assert_eq!(view["entries"].as_array().unwrap().len(), 3);
    }
    #[test]
    fn the_view_names_a_guest_another_project_runs() {
        let (dir, mut s, p) = fixture();
        let copy = |project: &str, phase: &str| Workspace {
            project_id: project.into(),
            definition_id: "d".into(),
            reference: "global:base".into(),
            source_revision: "a".repeat(64),
            name: format!("{phase} copy"),
            phase: phase.into(),
            revision: 3,
            generation: 1,
            error: None,
            job: None,
            deletion_committed: false,
            host: Default::default(),
        };
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        let o = s
            .dispatch(&request("source.register", json!({"path":other})))
            .unwrap()["project_id"]
            .as_str()
            .unwrap()
            .to_owned();
        // Inserted after the last dispatch: its refresh would inspect them.
        s.state
            .workspaces
            .insert("w-ready".into(), copy(&p, "ready"));
        s.state
            .workspaces
            .insert("w-stopped".into(), copy(&p, "stopped"));
        let view = s.view().unwrap();
        assert_eq!(view["selected_project"], o.as_str());
        assert!(view["workspaces"].as_array().unwrap().is_empty());
        assert_eq!(
            view["active"],
            json!([{"workspace_id":"w-ready","project_id":p,"project_label":"project","name":"ready copy","phase":"ready","revision":3,"pending":false}])
        );
        // A copy the service is still working on keeps others from starting too.
        let mut stopped = copy(&p, "stopped");
        stopped.job = Some(Job {
            action: "start".into(),
            request_id: "r".into(),
            runtime_revision: None,
            definition: None,
            with: vec![],
        });
        s.state.workspaces.insert("w-stopped".into(), stopped);
        assert_eq!(s.view().unwrap()["active"].as_array().unwrap().len(), 2);
    }
    #[test]
    fn unregistering_forgets_a_project_without_copies_and_keeps_its_files() {
        let (dir, mut s, p) = fixture();
        let unregister = |s: &mut Store, project: &str| {
            s.dispatch(&request("source.unregister", json!({"project_id":project})))
        };
        let copy = |phase: &str| Workspace {
            project_id: p.clone(),
            definition_id: "d".into(),
            reference: "global:base".into(),
            source_revision: "a".repeat(64),
            name: "copy".into(),
            phase: phase.into(),
            revision: 1,
            generation: 0,
            error: None,
            job: None,
            deletion_committed: false,
            host: Default::default(),
        };
        let definition = s.view().unwrap()["entries"][0]["definition_id"].clone();
        s.dispatch(&request(
            "environment.select",
            json!({"project_id":p,"definition_id":definition}),
        ))
        .unwrap();
        assert!(unregister(&mut s, "nope").is_err());
        assert!(
            s.dispatch(&request(
                "source.unregister",
                json!({"project_id":p,"extra":true})
            ))
            .is_err()
        );

        // A copy holds data: it is deleted first.
        s.state.workspaces.insert("w".into(), copy("prepared"));
        let refused = unregister(&mut s, &p).unwrap_err().to_string();
        assert!(refused.contains("Delete the project's copies"), "{refused}");
        assert!(s.state.projects.contains_key(&p));

        // A deleted copy does not; the record and its selection go.
        s.state.workspaces.insert("w".into(), copy("deleted"));
        assert_eq!(unregister(&mut s, &p).unwrap(), json!({"project_id":p}));
        assert!(!s.state.projects.contains_key(&p));
        assert!(!s.state.selections.contains_key(&p));
        let view = s.view().unwrap();
        assert!(view["selected_project"].is_null());
        assert!(view["projects"].as_array().unwrap().is_empty());
        assert!(unregister(&mut s, &p).is_err());

        // The folder is untouched, and registering it again restores its id.
        let folder = dir.path().join("project");
        assert!(folder.join(".devcontainer").is_dir());
        let again = s
            .dispatch(&request("source.register", json!({"path":folder})))
            .unwrap();
        assert_eq!(again["project_id"], p.as_str());
    }
    #[test]
    fn the_view_lists_every_projects_copies_with_its_project() {
        let (dir, mut s, p) = fixture();
        let copy = |project: &str, phase: &str| Workspace {
            project_id: project.into(),
            definition_id: "d".into(),
            reference: "global:base".into(),
            source_revision: "a".repeat(64),
            name: format!("{phase} copy"),
            phase: phase.into(),
            revision: 3,
            generation: 1,
            error: None,
            job: None,
            deletion_committed: false,
            host: Default::default(),
        };
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        let o = s
            .dispatch(&request("source.register", json!({"path":other})))
            .unwrap()["project_id"]
            .as_str()
            .unwrap()
            .to_owned();
        s.state
            .workspaces
            .insert("w-here".into(), copy(&o, "stopped"));
        s.state
            .workspaces
            .insert("w-there".into(), copy(&p, "prepared"));
        s.state
            .workspaces
            .insert("w-gone".into(), copy(&p, "deleted"));
        let view = s.view().unwrap();
        assert_eq!(view["selected_project"], o.as_str());
        assert_eq!(view["workspaces"].as_array().unwrap().len(), 1);
        let copies = view["copies"].as_array().unwrap();
        assert_eq!(copies.len(), 2);
        let here = copies
            .iter()
            .find(|c| c["workspace_id"] == "w-here")
            .unwrap();
        assert_eq!(here["project_id"], o.as_str());
        assert_eq!(here["project_label"], "other");
        assert_eq!(here["definition_missing"], true);
        assert_eq!(here["pending"], false);
        // Another project's definitions are not resolved: unknown, not false.
        let there = copies
            .iter()
            .find(|c| c["workspace_id"] == "w-there")
            .unwrap();
        assert_eq!(there["project_id"], p.as_str());
        assert_eq!(there["project_label"], "project");
        assert!(there.get("definition_changed").is_none());
        assert!(there.get("definition_missing").is_none());
        // Not prepared yet (no record): when is unknown, not 0.
        assert!(there.get("prepared_ms").is_none());
        let root = s.root("w-there");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("prepared.json"), "{}").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let view = s.view().unwrap();
        let there = view["copies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["workspace_id"] == "w-there")
            .unwrap();
        let ms = there["prepared_ms"].as_u64().unwrap();
        assert!(
            ms <= now + 1000 && now.saturating_sub(ms) < 60_000,
            "{ms} {now}"
        );
        assert!(view["workspaces"][0].get("prepared_ms").is_none());
    }
    /// A preparation takes only what the host offers now, each name once;
    /// the job keeps them, and what the host said about a copy shows in
    /// both of the view's lists.
    #[test]
    fn a_preparation_takes_what_the_host_offers() {
        let (_dir, mut s, p) = fixture();
        let local = id(&p, "project:.devcontainer/devcontainer.json").unwrap();
        let revision = s
            .resolver(&p)
            .unwrap()
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap()
            .source_revision;
        let with = |w: Value| {
            request(
                "environment.prepare",
                json!({"project_id":p,"definition_id":local,"source_revision":revision,"with":w}),
            )
        };
        assert_eq!(s.view().unwrap()["offers"], json!([]));
        let err = s.dispatch(&with(json!(["extra"]))).unwrap_err().to_string();
        assert!(err.contains("cannot prepare with \"extra\""), "{err}");
        s.offers = vec![
            Offer::new("extra", "Extra", true),
            Offer::agent("helper", "Helper", false, "anthropic-messages"),
        ];
        assert_eq!(
            s.view().unwrap()["offers"],
            json!([
                {"name": "extra", "label": "Extra", "opens": true, "kind": "tool"},
                {"name": "helper", "label": "Helper", "opens": false, "kind": "agent",
                 "api": "anthropic-messages"}
            ])
        );
        for bad in [
            json!(["extra", "extra"]),
            json!("extra"),
            json!([1]),
            json!(["other"]),
        ] {
            assert!(s.dispatch(&with(bad.clone())).is_err(), "{bad}");
        }
        assert!(s.state.workspaces.is_empty());
        let accepted = s.dispatch(&with(json!(["extra"]))).unwrap();
        let key = accepted["workspace_id"].as_str().unwrap().to_owned();
        let w = &s.state.workspaces[&key];
        assert_eq!(w.job.as_ref().unwrap().with, ["extra"]);
        assert!(s.view().unwrap()["copies"][0].get("host").is_none());

        let w = s.state.workspaces.get_mut(&key).unwrap();
        w.job = None;
        w.phase = "prepared".into();
        w.host = Some(serde_json::Map::from_iter([(
            "extra".to_owned(),
            json!({"version":"1.0"}),
        )]));
        let view = s.view().unwrap();
        assert_eq!(view["workspaces"][0]["host"]["extra"]["version"], "1.0");
        assert_eq!(view["copies"][0]["host"]["extra"]["version"], "1.0");
        // Kept in the registry as it is shown.
        let saved: Value = serde_json::to_value(&s.state.workspaces[&key]).unwrap();
        assert_eq!(saved["host"]["extra"]["version"], "1.0");
    }

    /// A host that says nothing adds nothing: no offers, an empty
    /// description, and the default `prepare_with` refuses names.
    #[test]
    fn the_default_host_adds_nothing() {
        let (dir, s, p) = fixture();
        let host = Unused;
        assert!(host.offers(&s.runtime).is_empty());
        assert!(host.describe(dir.path()).is_none());
        let resolved = s
            .resolver(&p)
            .unwrap()
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap();
        let with = ["extra".to_owned()];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let err = runtime
            .block_on(host.prepare_with(
                resolved,
                dir.path(),
                None,
                s.runtime.clone(),
                dir.path(),
                &with,
            ))
            .unwrap_err()
            .to_string();
        assert!(err.contains("adds nothing"), "{err}");
    }

    #[test]
    fn preparation_binds_exact_text_and_replay_never_creates_another_copy() {
        let (dir, mut s, p) = fixture();
        let local = id(&p, "project:.devcontainer/devcontainer.json").unwrap();
        let resolved = s
            .resolver(&p)
            .unwrap()
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap();
        let stale = request(
            "environment.prepare",
            json!({"project_id":p,"definition_id":local,"source_revision":"b".repeat(64)}),
        );
        assert!(s.dispatch(&stale).is_err());
        assert!(s.state.workspaces.is_empty());
        let r = request(
            "environment.prepare",
            json!({"project_id":p,"definition_id":local,"source_revision":resolved.source_revision}),
        );
        let first = s.dispatch(&r).unwrap();
        fs::write(
            dir.path().join("project/.devcontainer/devcontainer.json"),
            "{changed",
        )
        .unwrap();
        assert_eq!(s.dispatch(&r).unwrap(), first);
        assert_eq!(s.state.workspaces.len(), 1);
        assert_eq!(
            s.state
                .workspaces
                .values()
                .next()
                .unwrap()
                .job
                .as_ref()
                .unwrap()
                .definition
                .as_ref()
                .unwrap(),
            &resolved
        );
        let mut conflict = r.clone();
        conflict.params["definition_id"] = "other".into();
        assert!(s.dispatch(&conflict).is_err());
    }
    #[test]
    fn invalid_entry_cannot_prepare_and_interrupted_preparation_keeps_identity() {
        let (_dir, mut s, p) = fixture();
        let broken = id(&p, "project:.devcontainer/broken/devcontainer.json").unwrap();
        assert!(
            s.dispatch(&request(
                "environment.prepare",
                json!({"project_id":p,"definition_id":broken,"source_revision":"a".repeat(64)})
            ))
            .is_err()
        );
        let global = id(&p, "global:base").unwrap();
        let resolved = s.resolver(&p).unwrap().inspect("global:base").unwrap();
        s.dispatch(&request("environment.prepare",json!({"project_id":p,"definition_id":global,"source_revision":resolved.source_revision}))).unwrap();
        let key = s.state.workspaces.keys().next().unwrap().clone();
        let config = s.config.clone();
        drop(s);
        let s = Store::open(config).unwrap();
        assert_eq!(s.state.workspaces[&key].phase, "failed");
        assert!(
            s.state.workspaces[&key]
                .error
                .as_ref()
                .unwrap()
                .contains("interrupted")
        );
        assert!(s.state.workspaces[&key].job.is_none());
    }
    fn record(s: &mut Store, project: &str, phase: &str) -> String {
        let key = rpc::nonce().unwrap();
        s.state.workspaces.insert(
            key.clone(),
            Workspace {
                project_id: project.into(),
                definition_id: id(project, "global:base").unwrap(),
                reference: "global:base".into(),
                source_revision: "a".repeat(64),
                name: "Test copy".into(),
                phase: phase.into(),
                revision: 1,
                generation: 0,
                error: None,
                job: None,
                deletion_committed: false,
                host: Default::default(),
            },
        );
        key
    }
    fn snapshot(root: &Path) {
        use microvm::spec::{Home, Machine, Root, Spec};
        let dir = root.join("workspace");
        private_dir(root).unwrap();
        private_dir(&dir).unwrap();
        for name in ["states", "sessions", "captures"] {
            private_dir(&dir.join(name)).unwrap();
        }
        let mut session = Spec::new(
            Machine {
                cpus: 1,
                memory_mib: 256,
            },
            Root::Image {
                image: microvm::Artifact {
                    version: None,
                    path: root.join("image.sqfs"),
                    sha256: "a".repeat(64),
                },
                layers: vec![],
                keep_upper: None,
            },
            vec!["/probe".into()],
            "/workspace",
            180_000,
        );
        session.command.home = Home::Root;
        let profile = microvm::workspace::Profile {
            runtime: None,
            import: session.command.clone(),
            session,
            project_path: "/workspace".into(),
            exclude: vec![],
            incoming_ports: vec![],
            maintenance_ms: 30_000,
            base_layers: None,
            readiness: microvm::workspace::Readiness {
                port: 2222,
                prefix: "SSH-2.0".into(),
                timeout_ms: 10_000,
            },
        };
        let state = microvm::workspace::Snapshot {
            format: microvm::workspace::FORMAT.into(),
            creation_sha256: "a".repeat(64),
            profile,
            head: None,
            revision: 1,
            generation: 0,
            phase: microvm::workspace::Phase::Stopped,
            error: None,
            receipts: BTreeMap::new(),
            pending: BTreeMap::new(),
        };
        rpc::persist(
            &dir.join("workspace.json"),
            &serde_json::to_value(state).unwrap(),
        )
        .unwrap();
        fs::write(root.join("project-copy"), "private data").unwrap();
    }
    #[test]
    fn remove_failed_attempt_is_durable_replayable_and_retains_files() {
        let (_dir, mut s, p) = fixture();
        let key = record(&mut s, &p, "failed");
        let root = s.root(&key);
        private_dir(&root).unwrap();
        fs::write(root.join("partial"), "keep").unwrap();
        let before = s.view().unwrap()["entries"].clone();
        let r = request(
            "workspace.remove",
            json!({"workspace_id":key,"expected_revision":1}),
        );
        let mut stale = r.clone();
        stale.params["expected_revision"] = 0.into();
        assert!(s.dispatch(&stale).is_err());
        let result = s.dispatch(&r).unwrap();
        assert_eq!(s.dispatch(&r).unwrap(), result);
        let config = s.config.clone();
        drop(s);
        let mut s = Store::open(config).unwrap();
        s.refresh().unwrap();
        assert!(
            s.view().unwrap()["workspaces"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(s.view().unwrap()["entries"], before);
        assert_eq!(fs::read_to_string(root.join("partial")).unwrap(), "keep");
        assert_eq!(s.dispatch(&r).unwrap(), result);
    }
    /// A host that reads some copies: `{}` for one it found nothing in,
    /// nothing for one it cannot read.
    struct Describes;
    impl Host for Describes {
        fn check(&self, c: &room::prepare::Config) -> Result<()> {
            Unused.check(c)
        }
        fn prepare<'a>(
            &'a self,
            d: Resolved,
            p: &'a Path,
            o: Option<&'a room::import::Origin>,
            c: room::prepare::Config,
            r: &'a Path,
        ) -> HostFuture<'a, ()> {
            Unused.prepare(d, p, o, c, r)
        }
        fn start<'a>(
            &'a self,
            d: &'a Path,
            r: &'a Request,
            e: Option<&'a microvm::spec::Egress>,
            o: &'a microvm::spec::Owner,
        ) -> HostFuture<'a, microvm::workspace::Receipt> {
            Unused.start(d, r, e, o)
        }
        fn open<'a>(&'a self, d: &'a Path) -> HostFuture<'a, ()> {
            Unused.open(d)
        }
        fn connection(&self, d: &Path) -> Result<room::prepare::Connection> {
            Unused.connection(d)
        }
        fn describe(&self, d: &Path) -> Option<serde_json::Map<String, Value>> {
            let text = fs::read_to_string(d.join("described")).ok()?;
            Some(serde_json::from_str(&text).unwrap())
        }
    }
    /// The service describes every copy at rest when it starts: an old one
    /// gets its `host`, one with nothing in it shows `{}`, one the host
    /// cannot read keeps what it had, and a second start changes nothing.
    #[tokio::test]
    async fn the_service_describes_every_copy_when_it_starts() {
        let (_dir, mut s, p) = fixture();
        let old = record(&mut s, &p, "stopped");
        let empty = record(&mut s, &p, "prepared");
        let unread = record(&mut s, &p, "stopped");
        for key in [&old, &empty, &unread] {
            fs::create_dir_all(s.root(key)).unwrap();
        }
        fs::write(
            s.root(&old).join("described"),
            r#"{"tool":{"kind":"tool"}}"#,
        )
        .unwrap();
        fs::write(s.root(&empty).join("described"), "{}").unwrap();
        let kept = serde_json::Map::from_iter([("earlier".to_owned(), json!(true))]);
        s.state.workspaces.get_mut(&unread).unwrap().host = Some(kept.clone());
        let revisions: Vec<u64> = [&old, &empty, &unread]
            .iter()
            .map(|k| s.state.workspaces[*k].revision)
            .collect();
        let service = Service {
            store: Mutex::new(s),
            running: Mutex::new(BTreeSet::new()),
            catalog_save: Mutex::new(()),
            runtime: tokio::runtime::Handle::current(),
            host: Box::new(Describes),
        };
        service.describe_all().unwrap();
        let store = service.store.lock().unwrap();
        let view = store.view().unwrap();
        let host = |key: &str| {
            view["copies"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["workspace_id"] == key)
                .unwrap()
                .get("host")
                .cloned()
        };
        assert_eq!(host(&old), Some(json!({"tool":{"kind":"tool"}})));
        assert_eq!(host(&empty), Some(json!({})));
        assert_eq!(host(&unread), Some(Value::Object(kept)));
        assert_eq!(store.state.workspaces[&old].revision, revisions[0] + 1);
        assert_eq!(store.state.workspaces[&unread].revision, revisions[2]);
        // Saved as shown, and a second start finds nothing new.
        let saved: Value =
            serde_json::from_slice(&fs::read(store.config.registry.join("state.json")).unwrap())
                .unwrap();
        assert_eq!(saved["workspaces"][&empty]["host"], json!({}));
        let after: Vec<u64> = [&old, &empty, &unread]
            .iter()
            .map(|k| store.state.workspaces[*k].revision)
            .collect();
        drop(store);
        service.describe_all().unwrap();
        let store = service.store.lock().unwrap();
        for (k, r) in [&old, &empty, &unread].iter().zip(after) {
            assert_eq!(store.state.workspaces[*k].revision, r);
        }
    }
    #[tokio::test]
    async fn deletion_checks_confirmation_revision_owner_and_preserves_sources() {
        let (dir, mut s, p) = fixture();
        let key = record(&mut s, &p, "stopped");
        let root = s.root(&key);
        snapshot(&root);
        let r = request(
            "workspace.delete",
            json!({"workspace_id":key,"expected_revision":1,"confirm":true}),
        );
        let mut bad = r.clone();
        bad.params["confirm"] = false.into();
        assert!(s.dispatch(&bad).is_err());
        bad.params["confirm"] = true.into();
        bad.params["expected_revision"] = 0.into();
        assert!(s.dispatch(&bad).is_err());
        let lock = lock(&root.join("workspace/owner.lock")).unwrap();
        let receipt = s.dispatch(&r).unwrap();
        let job = s.state.workspaces[&key].job.clone().unwrap();
        let service = Service {
            store: Mutex::new(s),
            running: Mutex::new(BTreeSet::new()),
            catalog_save: Mutex::new(()),
            runtime: tokio::runtime::Handle::current(),
            host: Box::new(tests::Unused),
        };
        assert!(service.delete(&key, &root, &job).is_err());
        assert!(root.join("project-copy").exists());
        drop(lock);
        // A link inside the copy must not delete the original project.
        std::os::unix::fs::symlink(dir.path().join("project"), root.join("source-link")).unwrap();
        service.delete(&key, &root, &job).unwrap();
        assert!(!root.exists());
        assert!(
            dir.path()
                .join("project/.devcontainer/devcontainer.json")
                .exists()
        );
        assert!(dir.path().join("global/base/devcontainer.json").exists());
        assert_eq!(service.store.lock().unwrap().dispatch(&r).unwrap(), receipt);
        // Simulate restart between data removal and the final completion save.
        let config = service.store.lock().unwrap().config.clone();
        drop(service);
        let s = Store::open(config).unwrap();
        let service = Service {
            store: Mutex::new(s),
            running: Mutex::new(BTreeSet::new()),
            catalog_save: Mutex::new(()),
            runtime: tokio::runtime::Handle::current(),
            host: Box::new(tests::Unused),
        };
        service.delete(&key, &root, &job).unwrap();
    }
    #[tokio::test]
    async fn a_copy_prepared_and_never_started_is_deleted_without_a_workspace() {
        let (dir, mut s, p) = fixture();
        let key = record(&mut s, &p, "prepared");
        let root = s.root(&key);
        private_dir(&root).unwrap();
        fs::write(root.join("prepared.json"), "{}").unwrap();
        fs::create_dir(root.join("project")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("project"), root.join("source-link")).unwrap();
        let r = request(
            "workspace.delete",
            json!({"workspace_id":key,"expected_revision":1,"confirm":true}),
        );
        let mut bad = r.clone();
        bad.params["confirm"] = false.into();
        assert!(s.dispatch(&bad).is_err());
        let receipt = s.dispatch(&r).unwrap();
        assert_eq!(s.state.workspaces[&key].phase, "deleting");
        let job = s.state.workspaces[&key].job.clone().unwrap();
        assert_eq!(job.runtime_revision, None);
        let service = Service {
            store: Mutex::new(s),
            running: Mutex::new(BTreeSet::new()),
            catalog_save: Mutex::new(()),
            runtime: tokio::runtime::Handle::current(),
            host: Box::new(tests::Unused),
        };
        // A workspace that appeared meanwhile is never removed without its
        // tombstone.
        snapshot(&root);
        assert!(service.delete(&key, &root, &job).is_err());
        assert!(!service.store.lock().unwrap().state.workspaces[&key].deletion_committed);
        fs::remove_dir_all(root.join("workspace")).unwrap();
        service.delete(&key, &root, &job).unwrap();
        assert!(!root.exists());
        assert!(service.store.lock().unwrap().state.workspaces[&key].deletion_committed);
        assert!(
            dir.path()
                .join("project/.devcontainer/devcontainer.json")
                .exists()
        );
        assert_eq!(service.store.lock().unwrap().dispatch(&r).unwrap(), receipt);
        // A restart before the completion was saved deletes again, idempotently.
        let config = service.store.lock().unwrap().config.clone();
        drop(service);
        let service = Service {
            store: Mutex::new(Store::open(config).unwrap()),
            running: Mutex::new(BTreeSet::new()),
            catalog_save: Mutex::new(()),
            runtime: tokio::runtime::Handle::current(),
            host: Box::new(tests::Unused),
        };
        service.delete(&key, &root, &job).unwrap();
    }
    #[test]
    fn a_prepared_copy_whose_first_start_made_its_workspace_is_deleted_through_it() {
        let (_dir, mut s, p) = fixture();
        let key = record(&mut s, &p, "prepared");
        let root = s.root(&key);
        snapshot(&root);
        let revision = room::prepare::status(&root).unwrap().revision;
        s.dispatch(&request(
            "workspace.delete",
            json!({"workspace_id":key,"expected_revision":1,"confirm":true}),
        ))
        .unwrap();
        let job = s.state.workspaces[&key].job.clone().unwrap();
        assert_eq!(job.runtime_revision, Some(revision));
    }
    #[tokio::test]
    async fn relayer_takes_a_stopped_or_prepared_copy_and_a_restart_settles_it() {
        let (_dir, mut s, p) = fixture();
        for phase in ["ready", "starting", "stopping", "failed", "lost", "deleted"] {
            let key = record(&mut s, &p, phase);
            let params = json!({"workspace_id":key,"expected_revision":1});
            assert!(s.dispatch(&request("workspace.relayer", params)).is_err());
        }
        let prepared = record(&mut s, &p, "prepared");
        let params = json!({"workspace_id":prepared,"expected_revision":1});
        s.dispatch(&request("workspace.relayer", params)).unwrap();
        let key = record(&mut s, &p, "stopped");
        let root = s.root(&key);
        snapshot(&root);
        let stale = json!({"workspace_id":key,"expected_revision":0});
        assert!(s.dispatch(&request("workspace.relayer", stale)).is_err());
        let params = json!({"workspace_id":key,"expected_revision":1});
        let accepted = s.dispatch(&request("workspace.relayer", params)).unwrap();
        assert_eq!(accepted["completion"], "accepted");
        let w = &s.state.workspaces[&key];
        assert_eq!(w.phase, "relayering");
        let job = w.job.clone().unwrap();
        assert_eq!(
            (job.action.as_str(), job.runtime_revision),
            ("relayer", None)
        );
        // Nothing else is taken while it runs.
        let params = json!({"workspace_id":key,"expected_revision":2});
        assert!(s.dispatch(&request("workspace.start", params)).is_err());
        // A restart finds both interrupted: they go back to their phases,
        // and say that the copy keeps its earlier layers.
        let config = s.config.clone();
        drop(s);
        let service = Service {
            store: Mutex::new(Store::open(config).unwrap()),
            running: Mutex::new(BTreeSet::new()),
            catalog_save: Mutex::new(()),
            runtime: tokio::runtime::Handle::current(),
            host: Box::new(tests::Unused),
        };
        service.recover_relayers().unwrap();
        let store = service.store.lock().unwrap();
        for (id, phase) in [(&key, "stopped"), (&prepared, "prepared")] {
            let w = &store.state.workspaces[id];
            assert!(w.job.is_none());
            assert_eq!(w.phase, phase);
            assert!(w.error.is_some());
        }
    }
    #[tokio::test]
    async fn the_default_host_gives_no_copy_new_layers() {
        let (dir, s, _) = fixture();
        let current = s.runtime.clone();
        let copy = dir.path().join("copy");
        let prepared: room::prepare::Prepared = serde_json::from_slice(
            &fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/golden/upgrade-0.5.0/state/environments/registry/workspaces/7e3b5c0a9d2f4e6b8a1c3d5e7f9b0a2c/prepared.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let refused = tests::Unused
            .relayer(&prepared, current, &copy, "relayer-1")
            .await
            .unwrap_err();
        assert!(format!("{refused}").contains("cannot give"));
    }
    /// A host that records the egress of every start.
    struct Granted(std::sync::Arc<Mutex<Vec<Option<microvm::spec::Egress>>>>);
    impl Host for Granted {
        fn check(&self, _: &room::prepare::Config) -> Result<()> {
            Ok(())
        }
        fn prepare<'a>(
            &'a self,
            _: Resolved,
            _: &'a Path,
            _: Option<&'a room::import::Origin>,
            _: room::prepare::Config,
            _: &'a Path,
        ) -> HostFuture<'a, ()> {
            Box::pin(async { anyhow::bail!("unused") })
        }
        fn start<'a>(
            &'a self,
            _: &'a Path,
            _: &'a Request,
            egress: Option<&'a microvm::spec::Egress>,
            _: &'a microvm::spec::Owner,
        ) -> HostFuture<'a, microvm::workspace::Receipt> {
            self.0.lock().unwrap().push(egress.cloned());
            Box::pin(async { anyhow::bail!("recorded") })
        }
        fn open<'a>(&'a self, _: &'a Path) -> HostFuture<'a, ()> {
            Box::pin(async { anyhow::bail!("unused") })
        }
        fn connection(&self, _: &Path) -> Result<room::prepare::Connection> {
            anyhow::bail!("unused")
        }
    }
    #[tokio::test]
    async fn each_start_takes_the_grant_the_runtime_file_holds_then() {
        let (dir, s, _) = fixture();
        let path = s.config.runtime_config.clone();
        let seen = std::sync::Arc::new(Mutex::new(vec![]));
        let service = Service {
            store: Mutex::new(s),
            running: Mutex::new(BTreeSet::new()),
            catalog_save: Mutex::new(()),
            runtime: tokio::runtime::Handle::current(),
            host: Box::new(Granted(seen.clone())),
        };
        let request = Request {
            id: "start-1".into(),
            expected_revision: 1,
        };
        let root = dir.path().join("copy");
        let grant = json!({"allow":["example.com:443"]});
        let mut runtime = rpc::read_private(&path, 1024 * 1024).unwrap();
        // No grant, then one made while the service runs, then none again.
        let _ = service
            .start(&root, &request, &workspace_owner("w", "p", "n"))
            .await;
        runtime["ways_out"] = json!({"egress": grant});
        rpc::persist(&path, &runtime).unwrap();
        let _ = service
            .start(&root, &request, &workspace_owner("w", "p", "n"))
            .await;
        runtime["ways_out"] = json!({});
        rpc::persist(&path, &runtime).unwrap();
        let _ = service
            .start(&root, &request, &workspace_owner("w", "p", "n"))
            .await;
        // A runtime file that cannot be read starts nothing.
        fs::write(&path, "{").unwrap();
        assert!(
            service
                .start(&root, &request, &workspace_owner("w", "p", "n"))
                .await
                .is_err()
        );
        let seen = format!("{:?}", seen.lock().unwrap());
        assert_eq!(
            seen,
            r#"[None, Some(Egress { allow: ["example.com:443"], learn: false }), None]"#
        );
    }
    #[test]
    fn removal_actions_refuse_active_and_pending_copies_and_remove_refuses_prepared() {
        let (_dir, mut s, p) = fixture();
        for phase in [
            "ready",
            "preparing",
            "starting",
            "stopping",
            "lost",
            "prepared",
        ] {
            let key = record(&mut s, &p, phase);
            // A pending job also prevents refresh from observing a synthetic runtime.
            s.state.workspaces.get_mut(&key).unwrap().job = Some(Job {
                action: "start".into(),
                request_id: "pending".into(),
                runtime_revision: None,
                definition: None,
                with: vec![],
            });
            for action in ["workspace.remove", "workspace.delete"] {
                let mut params = json!({"workspace_id":key,"expected_revision":1});
                if action == "workspace.delete" {
                    params["confirm"] = true.into();
                }
                assert!(s.dispatch(&request(action, params)).is_err());
            }
        }
        let active = record(&mut s, &p, "ready");
        let root = s.root(&active);
        snapshot(&root);
        let path = root.join("workspace/workspace.json");
        let mut runtime = rpc::read_private(&path, 65536).unwrap();
        runtime["phase"] = "ready".into();
        rpc::persist(&path, &runtime).unwrap();
        assert!(
            s.dispatch(&request(
                "workspace.delete",
                json!({"workspace_id":active,"expected_revision":1,"confirm":true})
            ))
            .is_err()
        );
        assert!(root.join("project-copy").exists());
        let key = record(&mut s, &p, "prepared");
        assert!(
            s.dispatch(&request(
                "workspace.remove",
                json!({"workspace_id":key,"expected_revision":1})
            ))
            .is_err()
        );
    }
    #[test]
    fn extend_creates_local_definition_without_overwrite_and_export_resolves_in_second_project() {
        let (dir, mut s, p) = fixture();
        let ext = s
            .dispatch(&request(
                "environment.extend",
                json!({
                    "project_id": p,
                    "base_reference": "global:base",
                    "target_id": "m4-local",
                    "name": "M4 Local",
                    "env_key": "M4_MARKER",
                    "env_value": "local-value",
                    "marker_text": "m4-local"
                }),
            ))
            .unwrap();
        let def_id = ext["definition_id"].as_str().unwrap().to_owned();
        assert_eq!(
            ext["reference"],
            "project:.devcontainer/m4-local/devcontainer.json"
        );
        // Refuses to overwrite existing local extension.
        assert!(
            s.dispatch(&request(
                "environment.extend",
                json!({
                    "project_id": p,
                    "base_reference": "global:base",
                    "target_id": "m4-local"
                })
            ))
            .is_err()
        );
        let export_out = dir.path().join("project2/.devcontainer");
        let exported = s
            .dispatch(&request(
                "environment.export",
                json!({
                    "project_id": p,
                    "definition_id": def_id,
                    "out_path": export_out
                }),
            ))
            .unwrap();
        assert_eq!(exported["format"], "room-environment-export/1");
        let isolated = Resolver::new(Roots {
            project: dir.path().join("project2"),
            global: None,
            builtin: None,
        });
        let r = isolated
            .inspect("project:.devcontainer/devcontainer.json")
            .unwrap();
        assert_eq!(r.plan.container_env["M4_MARKER"], "local-value");
    }
    #[test]
    fn baseline_id_is_the_contract_digest() {
        // kai-comparison/1 binds this value; it must never change.
        let id = baseline_id(&"1".repeat(32), &"2".repeat(64), &"3".repeat(64)).unwrap();
        let canonical = format!(
            "[\"{}\",\"{}\",\"{}\"]",
            "1".repeat(32),
            "2".repeat(64),
            "3".repeat(64)
        );
        assert_eq!(id, microvm::hash::sha256_bytes(canonical.as_bytes()));
        assert_eq!(
            id,
            "e93572b7e0750ad524a0f36774bdf31652791531e5268f5b8fd17bcca287d45f"
        );
    }
    #[test]
    fn capture_is_busy_while_running_and_accepted_once_when_stopped() {
        let (_dir, mut s, p) = fixture();
        let running = record(&mut s, &p, "ready");
        let running_root = s.root(&running);
        snapshot(&running_root);
        let state = running_root.join("workspace/workspace.json");
        let mut v = rpc::read_private(&state, 1 << 20).unwrap();
        v["phase"] = "ready".into();
        rpc::persist(&state, &v).unwrap();
        let r = request(
            "baseline.capture",
            json!({"workspace_id":running,"expected_revision":1}),
        );
        let e = s.dispatch(&r).unwrap_err();
        assert!(format!("{e:#}").starts_with("busy:"), "{e:#}");
        let key = record(&mut s, &p, "stopped");
        let root = s.root(&key);
        snapshot(&root);
        let r = request(
            "baseline.capture",
            json!({"workspace_id":key,"expected_revision":1}),
        );
        let receipt = s.dispatch(&r).unwrap();
        assert_eq!(receipt["completion"], "accepted");
        assert_eq!(s.state.workspaces[&key].phase, "capturing");
        assert_eq!(
            s.state.workspaces[&key].job.as_ref().unwrap().action,
            "capture"
        );
        // Replay answers the same; a second capture meanwhile is busy.
        assert_eq!(s.dispatch(&r).unwrap(), receipt);
        let again = request(
            "baseline.capture",
            json!({"workspace_id":key,"expected_revision":2}),
        );
        assert!(format!("{:#}", s.dispatch(&again).unwrap_err()).starts_with("busy:"));
        let list = s.dispatch(&request("baseline.list", json!({}))).unwrap();
        assert_eq!(list["baselines"][0]["state"], "capturing");
        assert!(list["baselines"][0]["baseline_id"].is_null());
    }
    #[tokio::test]
    async fn kept_baseline_is_frozen_under_its_id_and_deleted_on_request() {
        let (dir, mut s, p) = fixture();
        let key = record(&mut s, &p, "stopped");
        let root = s.root(&key);
        snapshot(&root);
        let r = request(
            "baseline.capture",
            json!({"workspace_id":key,"expected_revision":1}),
        );
        s.dispatch(&r).unwrap();
        // A capture's exported tree, as microvm-workspace leaves it.
        let export = dir.path().join("export");
        fs::create_dir_all(export.join("src")).unwrap();
        fs::write(export.join("src/main.rs"), "fn main() {}\n").unwrap();
        let tree = microvm::tree::identify(&export).unwrap();
        let head = "4".repeat(64);
        let receipt: microvm::workspace::Receipt = serde_json::from_value(json!({
            "request":{"id":r.request_id,"expected_revision":1},
            "action":"capture","revision":2,"generation":0,"phase":"stopped",
            "head":head,"tree":tree,"error":null
        }))
        .unwrap();
        let service = Service {
            store: Mutex::new(s),
            running: Mutex::new(BTreeSet::new()),
            catalog_save: Mutex::new(()),
            runtime: tokio::runtime::Handle::current(),
            host: Box::new(tests::Unused),
        };
        service
            .keep_baseline(&key, &r.request_id, &receipt)
            .unwrap();
        let mut s = service.store.into_inner().unwrap();
        let id = baseline_id(&key, &head, &tree.sha256).unwrap();
        let got = s
            .dispatch(&request("baseline.get", json!({"baseline_id":id})))
            .unwrap();
        assert_eq!(got["state"], "ready");
        assert_eq!(got["head_sha256"], head);
        let source = PathBuf::from(got["tree"]["source"].as_str().unwrap());
        assert_eq!(source, s.baseline_tree(&id));
        // The digest is exactly that of the frozen path, and equals the capture's.
        assert_eq!(
            got["tree"]["sha256"],
            microvm::tree::identify(&source).unwrap().sha256
        );
        assert_eq!(got["tree"]["sha256"], tree.sha256);
        // Later edits of the export do not reach the baseline.
        fs::write(export.join("src/main.rs"), "changed\n").unwrap();
        assert_eq!(
            fs::read_to_string(source.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
        let d = request("baseline.delete", json!({"baseline_id":id,"confirm":true}));
        assert_eq!(s.dispatch(&d).unwrap()["deleted"], true);
        assert!(!s.baseline_root(&id).exists());
        assert!(
            s.dispatch(&request("baseline.get", json!({"baseline_id":id})))
                .is_err()
        );
        assert_eq!(s.dispatch(&d).unwrap()["deleted"], true);
    }
    /// A finished single-repository clone's directory as `room::clone` leaves it.
    fn finished_clone(dir: &Path) -> room::clone::MultiClone {
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join(".git")).unwrap();
        fs::write(tree.join(".git/HEAD"), "1111\n").unwrap();
        fs::write(tree.join("README.md"), "hello\n").unwrap();
        room::clone::MultiClone {
            directory: dir.to_owned(),
            record: room::clone::MultiRecord {
                format: room::clone::MULTI_FORMAT.into(),
                repos: vec![room::clone::RepoRecord {
                    origin: room::import::Origin {
                        path: None,
                        url: "https://github.com/owner/name.git".into(),
                        reference: None,
                        commit: "1".repeat(40),
                        tree: "2".repeat(40),
                    },
                    submodules: false,
                }],
                tree_sha256: microvm::tree::identify(&tree).unwrap().sha256,
            },
        }
    }
    #[test]
    fn a_clone_is_accepted_once_checked_and_refused_while_another_is_pending() {
        let (_dir, mut s, _) = fixture();
        for params in [
            json!({"url":"http://github.com/owner/name"}),
            json!({"url":"https://github.com/owner/name","ref":"--upload-pack=x"}),
            json!({"url":"https://github.com/owner/name","other":1}),
            json!({}),
        ] {
            assert!(
                s.dispatch(&request("source.clone", params.clone()))
                    .is_err(),
                "{params}"
            );
        }
        assert!(s.state.clones.is_empty());
        let r = request(
            "source.clone",
            json!({"url":"https://github.com/owner/name","ref":"v1"}),
        );
        let accepted = s.dispatch(&r).unwrap();
        assert_eq!(accepted["completion"], "accepted");
        assert_eq!(s.dispatch(&r).unwrap(), accepted, "replayed by request id");
        let id = accepted["clone_id"].as_str().unwrap();
        let view = s.dispatch(&request("environment.view", json!({}))).unwrap();
        assert_eq!(view["clones"][0]["clone_id"], id);
        assert_eq!(
            view["clones"][0]["url"],
            "https://github.com/owner/name.git"
        );
        assert_eq!(view["clones"][0]["reference"], "v1");
        assert_eq!(view["clones"][0]["state"], "cloning");
        let err = s
            .dispatch(&request(
                "source.clone",
                json!({"url":"https://github.com/owner/other"}),
            ))
            .unwrap_err();
        assert!(err.to_string().contains("pending"), "{err}");
    }
    #[test]
    fn an_interrupted_clone_fails_on_restart_and_is_not_resumed() {
        let (dir, mut s, _) = fixture();
        s.dispatch(&request(
            "source.clone",
            json!({"url":"https://github.com/owner/name"}),
        ))
        .unwrap();
        let config = s.config.clone();
        drop(s);
        let s = Store::open(config).unwrap();
        let c = s.state.clones.values().next().unwrap();
        assert_eq!(c.state, "failed");
        assert!(c.error.as_deref().unwrap().contains("interrupted"));
        drop(dir);
    }
    #[test]
    fn a_finished_clone_becomes_a_selected_project_with_its_origin_and_a_choice() {
        let (dir, mut s, _) = fixture();
        let accepted = s
            .dispatch(&request(
                "source.clone",
                json!({"url":"https://github.com/owner/name"}),
            ))
            .unwrap();
        let id = accepted["clone_id"].as_str().unwrap().to_owned();
        let clone = finished_clone(&dir.path().join("clone"));
        s.clone_done(&id, Ok(clone)).unwrap();
        let c = &s.state.clones[&id];
        assert_eq!(c.state, "ready");
        let project = c.project_id.clone().unwrap();
        assert_eq!(s.state.selected_project.as_deref(), Some(project.as_str()));
        let source = &s.state.projects[&project];
        assert_eq!(source.origin.as_ref().unwrap().commit, "1".repeat(40));
        // No definition of its own: the built-in fallback, selected and said why.
        assert_eq!(c.choice.as_ref().unwrap()["why"], "no_definition");
        let selection = &s.state.selections[&project];
        assert_eq!(selection.reference, "builtin:default");
        let view = s.dispatch(&request("environment.view", json!({}))).unwrap();
        assert!(
            view["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["reference"] == "builtin:default" && e["status"] == "valid")
        );
        assert_eq!(view["selection_missing"], false);
        // A failed clone says why and adds no project.
        let projects = s.state.projects.len();
        let failed = s
            .dispatch(&request(
                "source.clone",
                json!({"url":"https://github.com/owner/gone"}),
            ))
            .unwrap();
        let failed = failed["clone_id"].as_str().unwrap().to_owned();
        s.clone_done(
            &failed,
            Err(anyhow::anyhow!("the repository does not exist")),
        )
        .unwrap();
        assert_eq!(s.state.clones[&failed].state, "failed");
        assert!(
            s.state.clones[&failed]
                .error
                .as_deref()
                .unwrap()
                .contains("does not exist")
        );
        assert_eq!(s.state.projects.len(), projects);
    }
    #[test]
    fn multi_provider_and_multi_repo_source_clone_records_origins() {
        let (dir, mut s, _) = fixture();
        let accepted = s
            .dispatch(&request(
                "source.clone",
                json!({
                    "repos": [
                        {"url": "https://github.com/acme/api", "ref": "main"},
                        {"url": "https://gitlab.com/acme/platform/web", "ref": "v2.0", "path": "frontend"}
                    ],
                    "allow_hosts": ["cdn.example.org:443"]
                }),
            ))
            .unwrap();
        let id = accepted["clone_id"].as_str().unwrap().to_owned();
        let clone_dir = dir.path().join("multi-clone");
        let tree = clone_dir.join("tree");
        for sub in ["api", "frontend"] {
            fs::create_dir_all(tree.join(sub).join(".git")).unwrap();
            fs::write(tree.join(sub).join(".git/HEAD"), "1111\n").unwrap();
            fs::write(tree.join(sub).join("README.md"), sub).unwrap();
        }
        let multi = room::clone::MultiClone {
            directory: clone_dir,
            record: room::clone::MultiRecord {
                format: room::clone::MULTI_FORMAT.into(),
                repos: vec![
                    room::clone::RepoRecord {
                        origin: room::import::Origin {
                            path: Some("api".into()),
                            url: "https://github.com/acme/api.git".into(),
                            reference: Some("main".into()),
                            commit: "1".repeat(40),
                            tree: "2".repeat(40),
                        },
                        submodules: false,
                    },
                    room::clone::RepoRecord {
                        origin: room::import::Origin {
                            path: Some("frontend".into()),
                            url: "https://gitlab.com/acme/platform/web.git".into(),
                            reference: Some("v2.0".into()),
                            commit: "3".repeat(40),
                            tree: "4".repeat(40),
                        },
                        submodules: false,
                    },
                ],
                tree_sha256: microvm::tree::identify(&tree).unwrap().sha256,
            },
        };
        s.clone_done(&id, Ok(multi)).unwrap();
        let c = &s.state.clones[&id];
        assert_eq!(c.state, "ready");
        assert_eq!(c.origins.len(), 2);
        let project = c.project_id.clone().unwrap();
        let source = &s.state.projects[&project];
        assert!(source.origin.is_none());
        assert_eq!(source.origins.len(), 2);
        assert_eq!(source.origins[1].path.as_deref(), Some("frontend"));
        assert_eq!(
            source.origins[1].url,
            "https://gitlab.com/acme/platform/web.git"
        );
    }
    #[test]
    fn the_service_answers_a_request_over_its_private_socket() {
        let (_dir, store, _p) = fixture();
        let config = store.config.clone();
        // The service takes the registry's lease itself.
        drop(store);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (served, handle) = (config.clone(), runtime.handle().clone());
        // It has no way to be asked to stop: it runs until the tests end.
        std::thread::spawn(move || {
            let _ = serve(served, handle, Box::new(Unused));
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let answer = loop {
            let asked = request("capabilities.get", json!({}));
            match rpc::call_for(&config.runtime_dir, &asked, FORMAT) {
                Ok(answer) => break answer,
                // Not listening yet.
                Err(e) => assert!(std::time::Instant::now() < deadline, "{e}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["result"]["protocol"], FORMAT);
        // A client that connects and only then makes up its request is
        // waited for: the service reads with a time limit, not at once.
        let mut slow = rpc::connect(&config.runtime_dir).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let asked = request("capabilities.get", json!({}));
        rpc::write_frame(&mut slow, &serde_json::to_value(&asked).unwrap()).unwrap();
        let answer = rpc::read_frame(&mut slow).unwrap();
        assert_eq!(answer["request_id"], asked.request_id);
        assert_eq!(answer["ok"], true, "{answer}");
    }
    #[test]
    fn both_protocol_names_are_accepted_and_answered_in_kind() {
        let envelope = |format: &str| json!({"format":format,"request_id":"0".repeat(32),"method":"capabilities.get","params":{}});
        assert_eq!(parse_request(envelope(FORMAT)).unwrap().format, FORMAT);
        let legacy = parse_request(envelope(LEGACY_FORMAT)).unwrap();
        assert_eq!(legacy.format, LEGACY_FORMAT);
        assert!(parse_request(envelope("other-rpc/1")).is_err());
        let (_dir, mut s, _p) = fixture();
        let caps = s.dispatch(&legacy).unwrap();
        assert_eq!(caps["protocol"], LEGACY_FORMAT);
    }
    #[test]
    fn job_definition_with_float_customization_does_not_wedge_store_save() {
        let dir = tempfile::tempdir().unwrap();
        let dev_dir = dir.path().join("env");
        fs::create_dir_all(&dev_dir).unwrap();
        fs::write(
            dev_dir.join("devcontainer.json"),
            format!(
                r#"{{"image":"debian:bookworm@sha256:{}","customizations":{{"vscode":{{"settings":{{"editor.lineHeight":1.5}}}}}}}}"#,
                "a".repeat(64)
            ),
        )
        .unwrap();
        let resolved = room::definition::Resolver::inspect_standalone(&dev_dir).unwrap();
        let job = Job {
            action: "prepare".into(),
            request_id: "0".repeat(32),
            runtime_revision: None,
            definition: Some(resolved),
            with: vec![],
        };
        let encoded = serde_json::to_value(&job).unwrap();
        assert!(encoded.get("definition").is_none());
        // Strict canonical encoder must succeed (no float leaked into registry JSON).
        rpc::canonical(&encoded).unwrap();
    }
    #[test]
    fn deadline_reader_bounds_cumulative_trickle_time() {
        use std::io::Write as _;
        let (mut writer, reader) = UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            let mut framed = Deadline {
                stream: &reader,
                end: std::time::Instant::now() + Duration::from_millis(180),
            };
            rpc::read_frame(&mut framed)
        });
        // Declare a 10-byte frame, then trickle 1 byte every 50ms.
        writer.write_all(&10u32.to_be_bytes()).unwrap();
        for _ in 0..8 {
            if writer.write_all(b"x").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let err = handle.join().unwrap().unwrap_err();
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ),
            "{err}"
        );
    }
    #[tokio::test]
    async fn catalog_save_rejects_unknown_project_id_for_global_scope() {
        let (_dir, s, _p) = fixture();
        let service = Service {
            store: Mutex::new(s),
            running: Mutex::new(BTreeSet::new()),
            catalog_save: Mutex::new(()),
            runtime: tokio::runtime::Handle::current(),
            host: Box::new(tests::Unused),
        };
        let r = request(
            "catalog.save",
            json!({
                "publisher": "kombuse",
                "name": "rust",
                "version": "1.0.0",
                "scope": "global",
                "target_id": "rust-dev",
                "project_id": "nonexistent-project"
            }),
        );
        let err = service.handle_request(&r).unwrap_err().to_string();
        assert!(err.contains("unknown project"), "{err}");
    }
}
