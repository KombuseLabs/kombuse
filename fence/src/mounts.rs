//! The box's file system and namespaces, built by bubblewrap (`bwrap`).
//!
//! fence does not mount anything itself: it hands bubblewrap one argument
//! list, the way kernel-mesh's evalbox did as a shell script. What the list
//! does, in order:
//!
//! 1. New user, PID, network, IPC and (where possible) cgroup namespaces;
//!    the box dies with fence. The network namespace has only `lo`.
//! 2. `/` read-only, a new `/dev` and `/proc`, a new `/tmp` in memory
//!    capped at `box.tmp_size`.
//! 3. The paths of the policy, parents before children: each `box.empty`
//!    and `box.scratch` directory becomes an empty one; `files.read` paths
//!    are bound read-only, `files.write` paths writable; `files.hide` paths
//!    and the sockets found below `box.hide_sockets` are covered by an empty
//!    read-only directory or by `/dev/null`.
//! 4. The programs the command line names (the command itself, found on
//!    `PATH` outside the box, and every argument that is an absolute path to
//!    a file), and fence itself, each as the one file it is, where they
//!    would not be there otherwise: a link such as `~/.local/bin/claude` may
//!    point into a hidden directory.
//! 5. The emptied directories turn read-only; the command starts in the
//!    working directory.
//!
//! Paths that do not exist are passed over, except writable ones below the
//! run's directory, which fence creates.

use std::ffi::OsString;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::policy::Resolved;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Empty,
    Scratch,
    Read,
    Program,
    Write,
    Hide,
}

#[derive(Clone, Debug)]
struct Op {
    kind: Kind,
    dest: PathBuf,
    src: PathBuf,
}

/// bubblewrap's arguments, up to the command.
pub fn bwrap_args(
    r: &Resolved,
    cwd: &Path,
    programs: &[PathBuf],
    sockets: &[PathBuf],
) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(OsString::from));
    push(&[
        "--die-with-parent",
        "--unshare-user",
        "--unshare-pid",
        "--unshare-net",
        "--unshare-ipc",
        "--unshare-cgroup-try",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
    ]);
    let size = r.tmp_bytes.to_string();
    push(&["--size", &size, "--tmpfs", "/tmp"]);

    let mut ops: Vec<Op> = Vec::new();
    let mut op = |kind: Kind, dest: &Path, src: &Path| {
        ops.push(Op {
            kind,
            dest: dest.to_path_buf(),
            src: src.to_path_buf(),
        })
    };
    for p in &r.empty {
        if p.is_dir() {
            op(Kind::Empty, p, p);
        }
    }
    for p in &r.scratch {
        if p.is_dir() {
            op(Kind::Scratch, p, p);
        }
    }
    for p in &r.read {
        if p.exists() {
            op(Kind::Read, p, p);
        }
    }
    for p in &r.write {
        if p.exists() {
            op(Kind::Write, p, p);
        }
    }
    for p in r.hide.iter().chain(sockets) {
        if p.symlink_metadata().is_ok() {
            op(Kind::Hide, p, p);
        }
    }
    // `files.hide` always wins over `programs`: never bind back a file at or
    // under a hidden path even when named on argv or reached via a symlink.
    let hidden = |q: &Path| r.hide.iter().any(|h| q.starts_with(h));
    for p in programs {
        let Ok(real) = p.canonicalize() else { continue };
        if !real.is_file() || hidden(&real) || hidden(p) {
            continue;
        }
        if !r.visible(&real) {
            op(Kind::Program, &real, &real);
        }
        if *p != real && !r.visible(p) {
            op(Kind::Program, p, &real);
        }
    }
    ops.sort_by(|x, y| {
        (x.dest.components().count(), x.kind).cmp(&(y.dest.components().count(), y.kind))
    });
    ops.dedup_by(|x, y| x.dest == y.dest && x.kind == y.kind);

    for o in &ops {
        let d = o.dest.as_os_str().to_owned();
        let s = o.src.as_os_str().to_owned();
        match o.kind {
            Kind::Empty | Kind::Scratch => a.extend(["--tmpfs".into(), d]),
            Kind::Read | Kind::Program => a.extend(["--ro-bind".into(), s, d]),
            Kind::Write => a.extend(["--bind".into(), s, d]),
            Kind::Hide => {
                if o.dest.is_dir() && !o.dest.is_symlink() {
                    a.extend(["--tmpfs".into(), d.clone(), "--remount-ro".into(), d]);
                } else {
                    a.extend(["--ro-bind".into(), "/dev/null".into(), d]);
                }
            }
        }
    }
    for p in &r.empty {
        if p.is_dir() {
            a.extend(["--remount-ro".into(), p.as_os_str().to_owned()]);
        }
    }
    a.extend(["--chdir".into(), cwd.as_os_str().to_owned()]);
    a
}

/// The sockets below `roots`: files of type socket, found without following
/// links or leaving a root's file system, at most 8 levels down. Paths
/// below `skip` (directories the box empties anyway) are left out, and so
/// are directories fence cannot list.
pub fn find_sockets(roots: &[PathBuf], skip: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for root in roots {
        let Ok(meta) = root.symlink_metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        walk(root, meta.dev(), skip, 0, &mut found);
    }
    found.sort();
    found.dedup();
    found
}

fn walk(dir: &Path, dev: u64, skip: &[PathBuf], depth: usize, found: &mut Vec<PathBuf>) {
    if depth > 8 || skip.iter().any(|s| dir.starts_with(s)) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let Ok(meta) = p.symlink_metadata() else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_socket() {
            if !skip.iter().any(|s| p.starts_with(s)) {
                found.push(p);
            }
        } else if ft.is_dir() && meta.dev() == dev {
            walk(&p, dev, skip, depth + 1, found);
        }
    }
}

/// The programs a command line names: the command, looked up on `path` when
/// it has no slash, and the arguments that are absolute paths to files.
pub fn programs(cmd: &[OsString], path: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(first) = cmd.first()
        && let Some(found) = which(first, path)
    {
        out.push(found);
    }
    for arg in cmd.iter().skip(1) {
        let p = Path::new(arg);
        if p.is_absolute() && p.is_file() {
            out.push(p.to_path_buf());
        }
    }
    out
}

/// Looks a command up the way a shell does: a name with a slash is itself,
/// otherwise the first executable file on `path`.
pub fn which(name: &std::ffi::OsStr, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let p = Path::new(name);
    if p.components().count() > 1 || name.to_string_lossy().contains('/') {
        return std::path::absolute(p).ok().filter(|p| p.is_file());
    }
    for dir in std::env::split_paths(path?) {
        let candidate = dir.join(p);
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Policy, Vars};

    fn strs(a: &[OsString]) -> Vec<String> {
        a.iter().map(|s| s.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn parents_first_and_emptied_dirs_closed() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let km = home.join(".km");
        let work = t.path().join("work");
        let cargo = home.join(".cargo");
        for d in [
            &km.join("bin"),
            &work,
            &cargo,
            &km.join("var/fence/s1/claude"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(cargo.join("credentials.toml"), "secret").unwrap();
        let vars = Vars {
            home: home.clone(),
            cwd: work.clone(),
            box_dir: km.join("var/fence/s1"),
            uid: 4242,
            km_home: Some(km.clone()),
        };
        let mut p = Policy::base();
        p.merge(
            Policy::parse(
                "[box]\nempty = [\"$KM_HOME\"]\n[files]\nread = [\"$KM_HOME/bin\", \"~/.cargo\"]\nwrite = [\"$BOX/claude\"]\nhide = [\"~/.cargo/credentials.toml\"]\n",
                "t",
            )
            .unwrap(),
        );
        let r = p.resolve(&vars).unwrap();
        let a = strs(&bwrap_args(&r, &work, &[], &[]));
        let pos = |needle: &[&str]| {
            a.windows(needle.len())
                .position(|w| w == needle)
                .unwrap_or_else(|| panic!("{needle:?} not in {a:?}"))
        };
        let h = home.to_str().unwrap();
        let k = km.to_str().unwrap();
        let tmpfs_home = pos(&["--tmpfs", h]);
        let tmpfs_km = pos(&["--tmpfs", k]);
        let cargo_s = cargo.to_str().unwrap();
        let read_cargo = pos(&["--ro-bind", cargo_s, cargo_s]);
        let creds = cargo.join("credentials.toml");
        let hide = pos(&["--ro-bind", "/dev/null", creds.to_str().unwrap()]);
        let claude = km.join("var/fence/s1/claude");
        let c = claude.to_str().unwrap();
        let write = pos(&["--bind", c, c]);
        let close_home = pos(&["--remount-ro", h]);
        assert!(tmpfs_home < tmpfs_km && tmpfs_km < write);
        assert!(tmpfs_home < read_cargo && read_cargo < hide);
        assert!(write < close_home && hide < close_home);
        assert!(pos(&["--size", &(4u64 << 30).to_string(), "--tmpfs", "/tmp"]) < tmpfs_home);
        assert_eq!(
            a[a.len() - 2..],
            ["--chdir".to_string(), work.to_string_lossy().into()]
        );
        // /run/user/4242 does not exist here, so nothing is mounted for it.
        assert!(!a.iter().any(|s| s.contains("/run/user/4242")));
    }

    #[test]
    fn programs_in_hidden_places_are_let_through() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let real = home.join("src/target/release/agent");
        let link = home.join(".local/bin/agent");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::fs::write(&real, "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let work = t.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let vars = Vars {
            home: home.clone(),
            cwd: work.clone(),
            box_dir: t.path().join("box"),
            uid: 1,
            km_home: None,
        };
        let r = Policy::base().resolve(&vars).unwrap();
        let a = strs(&bwrap_args(&r, &work, std::slice::from_ref(&link), &[]));
        let real_s = real.canonicalize().unwrap().to_string_lossy().into_owned();
        let link_s = link.to_string_lossy().into_owned();
        assert!(a.windows(3).any(|w| w == ["--ro-bind", &real_s, &real_s]));
        assert!(a.windows(3).any(|w| w == ["--ro-bind", &real_s, &link_s]));
    }

    #[test]
    fn sockets_are_found() {
        let t = tempfile::tempdir().unwrap();
        let sub = t.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        let _l = std::os::unix::net::UnixListener::bind(sub.join("s.sock")).unwrap();
        let _k = std::os::unix::net::UnixListener::bind(t.path().join("skip.sock")).unwrap();
        std::fs::write(t.path().join("plain"), "").unwrap();
        let found = find_sockets(&[t.path().to_path_buf()], &[t.path().join("skip.sock")]);
        assert_eq!(found, [sub.join("s.sock")]);
    }

    #[test]
    fn which_finds_executables() {
        let path = std::env::var_os("PATH");
        let sh = which("sh".as_ref(), path.as_deref()).unwrap();
        assert!(sh.is_absolute());
        assert!(which("no-such-program-xyz".as_ref(), path.as_deref()).is_none());
    }

    #[test]
    fn hidden_file_is_never_rebound_from_programs_argv() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        let secret_dir = home.join("secret");
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let secret_file = secret_dir.join("key.txt");
        std::fs::write(&secret_file, "top-secret").unwrap();

        let vars = Vars {
            home,
            cwd: work.clone(),
            box_dir: dir.path().join("box"),
            uid: 1,
            km_home: None,
        };
        let mut r = Policy::base().resolve(&vars).unwrap();
        r.hide.push(secret_dir.canonicalize().unwrap());
        let args = strs(&bwrap_args(
            &r,
            &work,
            std::slice::from_ref(&secret_file),
            &[],
        ));
        let secret_str = secret_file.canonicalize().unwrap();
        let secret_str = secret_str.to_string_lossy();
        assert!(
            !args.iter().any(|a| a == secret_str.as_ref()),
            "hidden path must not be mounted back via programs: {args:?}"
        );
    }
}
