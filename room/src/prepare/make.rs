//! Explicit image, project and access preparation. Text discovery never calls this.
use crate::prepare::{Caller, Config, Prepared, access, bootstrap};
use anyhow::{Context, Result, bail, ensure};
use microvm::{
    Artifact, hash,
    spec::{Command, GuestFile, Home, Root, Spec, User},
};
use std::{collections::BTreeMap, fs, os::unix::fs::DirBuilderExt, path::Path};
use tokio::process::Command as Process;

/// Pin a file by its canonical path and SHA-256.
pub fn pin(path: &Path) -> Result<Artifact> {
    Ok(Artifact {
        path: fs::canonicalize(path)?,
        version: None,
        sha256: hash::sha256_file(path)?,
    })
}
/// Write a new file whole with `mode` and flush it; an existing file is refused.
pub fn write(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}
/// Run a subprocess to its end; a failure carries its status and standard error.
pub async fn checked(command: &mut Process) -> Result<Vec<u8>> {
    let out = command.kill_on_drop(true).output().await?;
    ensure!(
        out.status.success(),
        "subprocess failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}
/// `docker image inspect` of the definition's image. Preparation never
/// pulls: an image that is not on this machine is refused with what to run.
async fn inspect(image: &str) -> Result<Vec<u8>> {
    let out = Process::new("docker")
        .args(["image", "inspect", image])
        .kill_on_drop(true)
        .output()
        .await
        .context("cannot run docker, which preparation takes the image from")?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = String::from_utf8_lossy(&out.stderr);
    match not_here(&said, image) {
        Some(sentence) => bail!("{sentence}"),
        None => bail!("subprocess failed ({}): {said}", out.status),
    }
}

/// What to tell the user when Docker's answer `said` means that `image` is
/// not on this machine.
fn not_here(said: &str, image: &str) -> Option<String> {
    said.to_ascii_lowercase()
        .contains("no such image")
        .then(|| format!("This image is not on this machine. Run: docker pull {image}"))
}

/// Resolve `path` by canonicalizing its deepest existing ancestor and
/// re-attaching the non-existent tail. Refuses `..` components inside the
/// non-existent tail so symlinked or non-normalized paths cannot hide that a
/// preparation directory lies inside the imported project.
fn resolved(path: &Path) -> Result<std::path::PathBuf> {
    let mut cur = path.to_path_buf();
    let mut tail = Vec::new();
    loop {
        match fs::canonicalize(&cur) {
            Ok(mut real) => {
                for seg in tail.into_iter().rev() {
                    real.push(seg);
                }
                return Ok(real);
            }
            Err(_) => {
                let Some(last) = cur.components().next_back() else {
                    return Ok(path.to_path_buf());
                };
                match last {
                    std::path::Component::Normal(name) => {
                        tail.push(name.to_os_string());
                        if !cur.pop() {
                            return Ok(path.to_path_buf());
                        }
                    }
                    std::path::Component::CurDir => {
                        if !cur.pop() {
                            return Ok(path.to_path_buf());
                        }
                    }
                    std::path::Component::ParentDir => {
                        anyhow::bail!(
                            "preparation directory contains unresolved parent traversal: {}",
                            path.display()
                        );
                    }
                    std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                        return Ok(path.to_path_buf());
                    }
                }
            }
        }
    }
}

/// Validate that cloned repository origins match the on-disk `.git` directories
/// in `project` and do not collide or escape the project tree.
fn validate_origins(
    project: &Path,
    origin: Option<&room::import::Origin>,
    origins: &[room::import::Origin],
) -> Result<()> {
    ensure!(
        !(origin.is_some() && !origins.is_empty()),
        "cannot specify both a single origin and multi-repository origins"
    );
    if origin.is_some() {
        ensure!(project.join(".git").is_dir(), "a clone's tree has no .git");
        return Ok(());
    }
    if origins.is_empty() {
        return Ok(());
    }
    ensure!(origins.len() <= 16, "too many cloned repository origins");
    let mut seen: Vec<Vec<&str>> = Vec::with_capacity(origins.len());
    for entry in origins {
        match entry.path.as_deref() {
            None => {
                ensure!(
                    origins.len() == 1,
                    "multi-repository origins must each declare a relative path"
                );
                ensure!(project.join(".git").is_dir(), "a clone's tree has no .git");
            }
            Some(rel) => {
                ensure!(
                    !rel.is_empty()
                        && rel.len() <= 128
                        && !rel.starts_with('/')
                        && !rel.ends_with('/')
                        && !rel.contains(['\\', '\0'])
                        && !rel.bytes().any(|b| b.is_ascii_control()),
                    "invalid cloned repository path {rel:?}"
                );
                let parts: Vec<&str> = rel.split('/').collect();
                ensure!(
                    (1..=4).contains(&parts.len())
                        && parts.iter().all(|c| {
                            !c.is_empty()
                                && *c != "."
                                && *c != ".."
                                && *c != ".git"
                                && !c.starts_with('-')
                                && !room::import::is_excluded_name(c, true)
                        }),
                    "invalid cloned repository path {rel:?}"
                );
                for prev in &seen {
                    let overlap = prev.len().min(parts.len());
                    ensure!(
                        prev[..overlap] != parts[..overlap],
                        "cloned repository paths overlap: {rel:?} and {:?}",
                        prev.join("/")
                    );
                }
                seen.push(parts);
                ensure!(
                    project.join(rel).join(".git").is_dir(),
                    "cloned repository {rel:?} has no .git"
                );
            }
        }
    }
    Ok(())
}

/// Prepare a frozen project/profile without starting its workspace session.
/// `directory` must not exist. Partial failures retain evidence but no prepared record.
/// `origin` says that `project` is the tree of a clone (`room::clone`), whose
/// `.git` is imported too.
pub async fn prepare(
    definition: room::definition::Resolved,
    project: &Path,
    origin: Option<&room::import::Origin>,
    config: Config,
    caller: &impl Caller,
    directory: &Path,
) -> Result<Prepared> {
    prepare_with_origins(definition, project, origin, &[], config, caller, directory).await
}

/// [`prepare`], also accepting multi-repository clone `origins` (each naming
/// its relative subdirectory under `project`, whose `.git` is imported and
/// checked in).
pub async fn prepare_with_origins(
    definition: room::definition::Resolved,
    project: &Path,
    origin: Option<&room::import::Origin>,
    origins: &[room::import::Origin],
    config: Config,
    caller: &impl Caller,
    directory: &Path,
) -> Result<Prepared> {
    let guest = room::platform::Guest::host().with_context(|| {
        format!(
            "environments need Linux or macOS on x86_64 or arm64, not {}",
            room::platform::host_name()
        )
    })?;
    ensure!(
        config.session_ms >= 300_000,
        "session lifetime must be at least five minutes"
    );
    let directory = std::path::absolute(directory)?;
    let project = fs::canonicalize(project)?;
    ensure!(
        !resolved(&directory)?.starts_with(&project),
        "preparation must be outside the imported project"
    );
    validate_origins(&project, origin, origins)?;
    caller.check().await?;
    config.ssh.read(32 * 1024 * 1024)?;
    config.keygen.read(32 * 1024 * 1024)?;
    let backend = config.runtime.setup.backend(config.runtime.backend).await?;
    let image = &definition.plan.image;
    // Keep this first qualified profile explicit; no image-provided entrypoint or host mount runs.
    let inspected = inspect(image).await?;
    let inspected: Vec<serde_json::Value> = serde_json::from_slice(&inspected)?;
    let info = inspected.first().context("missing image inspection")?;
    ensure!(
        info["Os"] == "linux" && info["Architecture"] == guest.docker_arch,
        "image must be {} on this host (it is {}/{}); guests run without emulation",
        guest.docker_platform,
        info["Os"].as_str().unwrap_or("?"),
        info["Architecture"].as_str().unwrap_or("?")
    );
    let ic = &info["Config"];
    ensure!(
        matches!(ic["User"].as_str(), None | Some("" | "root" | "0" | "0:0")),
        "image USER conflicts with managed workspace identities"
    );
    ensure!(
        ic["Volumes"].is_null()
            && (ic["OnBuild"].is_null() || ic["OnBuild"].as_array().is_some_and(Vec::is_empty)),
        "image volumes/ONBUILD are unsupported"
    );
    fs::DirBuilder::new().mode(0o700).create(&directory)?;
    for name in caller.files() {
        write(&directory.join(name), b"", 0o600)?;
    }
    let recipe = microvm::image::Recipe {
        name: "environment".into(),
        text: format!("FROM --platform={} {image}\n", guest.docker_platform),
    };
    let cache = directory.join("image");
    let mksquashfs = config.runtime.setup.mksquashfs_program();
    let (image_info, _) =
        microvm::image::build_with(&recipe, &cache, &backend, &mksquashfs).await?;
    let mut env = image_info.environment();
    for key in [
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "BASH_ENV",
        "ENV",
        "SSH_AUTH_SOCK",
        "SSH_AGENT_PID",
    ] {
        env.remove(key);
    }
    env.extend(definition.plan.container_env.clone());
    env.extend([
        ("HOME".into(), "/home/1000".into()),
        ("USER".into(), "kai".into()),
        ("LOGNAME".into(), "kai".into()),
        ("SHELL".into(), "/job/login.sh".into()),
    ]);
    caller.guest_path(&mut env);
    let scripts = bootstrap::scripts(&definition, &env, || caller.bootstrap())?;
    let access_layer = access::layer(&caller.access_files()?, &directory, &mksquashfs).await?;
    let mut layers = vec![access_layer];
    layers.extend(caller.layers(&directory).await?);
    let inputs = directory.join("inputs");
    fs::create_dir(&inputs)?;
    let mut files = BTreeMap::new();
    for (name, text) in scripts {
        let path = inputs.join(&name);
        write(
            &path,
            text.as_bytes(),
            if name.ends_with(".sh") { 0o755 } else { 0o644 },
        )?;
        files.insert(name, pin(&path)?);
    }
    access::keys(&config.keygen.path, &inputs, &mut files).await?;
    let is_clone = origin.is_some() || !origins.is_empty();
    let mut source = room::import::Source::register(&project, "environment")?;
    source.origin = origin.cloned();
    source.origins = origins.to_vec();
    let tree_path = directory.join("project");
    let report = room::import::copy(&source, &tree_path)?;
    write(
        &directory.join("import.json"),
        &serde_json::to_vec_pretty(&report)?,
        0o600,
    )?;
    let tree = microvm::tree::identify(&tree_path)?;
    let mut session = Spec::new(
        config.machine,
        Root::Image {
            image: image_info.artifact(&cache),
            layers,
            keep_upper: None,
        },
        vec!["/bin/sh".into(), "/job/bootstrap.sh".into()],
        "/workspace",
        config.session_ms,
    );
    session.command.home = Home::Root;
    session.command.cwd = "/workspace".into();
    session.command.env = BTreeMap::from([("PATH".into(), microvm::image::DEFAULT_PATH.into())]);
    session.files = files
        .into_iter()
        .map(|(name, artifact)| GuestFile {
            guest_path: format!("/job/{name}"),
            artifact,
        })
        .collect();
    // The ports are the copy's; its egress is granted at each start
    // (`Session::egress`), so a grant made after preparation reaches it.
    session.ways_out.ports = config.ways_out.ports.clone();
    let import = Command {
        argv: vec!["/bin/true".into()],
        env: BTreeMap::new(),
        cwd: "/workspace".into(),
        user: Some(User {
            uid: 1000,
            gid: 1000,
        }),
        home: Home::Root,
        timeout_ms: 30_000,
    };
    let profile = microvm::workspace::Profile {
        runtime: Some(config.runtime.clone()),
        session,
        import,
        project_path: "/workspace".into(),
        exclude: room::import::exclusions_for_clone(is_clone)
            .map(str::to_string)
            .collect(),
        incoming_ports: definition.plan.forward_ports.clone(),
        readiness: access::readiness(),
        maintenance_ms: 300_000,
        // Every layer here is given anew to each session: the access layer
        // and the caller's (an editor's, a terminal's). The state is kept
        // against the image alone, and the check-in merge reads none of
        // them.
        base_layers: Some(0),
    };
    profile.validate()?;
    let prepared = Prepared {
        format: room::definition::wire::format("prepared"),
        definition,
        project,
        origin: origin.cloned(),
        origins: origins.to_vec(),
        creation: microvm::workspace::Creation { profile, tree },
        config,
        guest_env: env,
    };
    write(
        &directory.join("prepared.json"),
        &serde_json::to_vec_pretty(&prepared)?,
        0o600,
    )?;
    fs::File::open(&directory)?.sync_all()?;
    Ok(prepared)
}

#[cfg(test)]
mod image_tests {
    use super::not_here;

    #[test]
    fn an_image_that_is_not_here_is_named_with_the_pull_that_fetches_it() {
        let image = "buildpack-deps:bookworm@sha256:f53c";
        let said = format!("Error response from daemon: No such image: {image}\n");
        assert_eq!(
            not_here(&said, image).as_deref(),
            Some(
                "This image is not on this machine. Run: docker pull buildpack-deps:bookworm@sha256:f53c"
            )
        );
        assert_eq!(
            not_here("Error: No such Image: x", "x").as_deref(),
            Some("This image is not on this machine. Run: docker pull x")
        );
        assert!(not_here("Cannot connect to the Docker daemon", image).is_none());
    }

    #[test]
    fn resolved_detects_symlinked_preparation_directory_inside_project_and_rejects_unresolved_dotdot()
     {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let link = dir.path().join("link-to-project");
        std::os::unix::fs::symlink(&project, &link).unwrap();
        let project_real = std::fs::canonicalize(&project).unwrap();
        let through_link = super::resolved(&link.join("nested/prep")).unwrap();
        assert!(
            through_link.starts_with(&project_real),
            "expected {through_link:?} inside {project_real:?}"
        );
        // Unresolved `..` inside a non-existent segment fails closed.
        assert!(super::resolved(&dir.path().join("missing/../project/prep")).is_err());
    }
}
