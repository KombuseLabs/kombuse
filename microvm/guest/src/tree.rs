//! Bounded project import/export inside the guest. Symlinks remain links;
//! no link is followed and excluded directories are never traversed.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};

/// Resolve a directory below `root`, refusing symlinks in every component.
/// Only ordinary absolute paths outside the init's mounts are accepted.
pub fn directory(root: &Path, path: &str, create: bool) -> io::Result<PathBuf> {
    if !path.starts_with('/')
        || path.len() <= 1
        || path.len() > 4096
        || path[1..]
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
        || ["job", "proc", "sys", "dev", "tmp"]
            .contains(&path[1..].split('/').next().unwrap_or_default())
    {
        return Err(io::Error::other("invalid root tree path"));
    }
    let mut target = root.to_path_buf();
    for part in Path::new(path).components() {
        if let Component::Normal(part) = part {
            target.push(part);
            match fs::symlink_metadata(&target) {
                Ok(meta) if meta.is_dir() => {}
                Err(err) if create && err.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&target)?
                }
                Err(err) => return Err(err),
                _ => return Err(io::Error::other("tree path is not a real directory")),
            }
        }
    }
    Ok(target)
}

/// The most entries, directories and files, a tree may hold (matches host `microvm::tree::MAX_ENTRIES`).
pub const MAX_ENTRIES: usize = 65_536;

/// Copy a tree into a new destination, optionally giving it to a user.
/// Like the host's tree contract: at most [`MAX_ENTRIES`] (65536) entries and 256 MiB; links
/// are copied as links, permission bits are retained, special files fail.
pub fn copy(
    source: &Path,
    target: &Path,
    exclude: &[String],
    owner: Option<(u32, u32)>,
) -> io::Result<()> {
    if !fs::symlink_metadata(source)?.is_dir() {
        return Err(io::Error::other("tree source is not a real directory"));
    }
    let mut budget = Budget {
        entries: 0,
        bytes: 0,
    };
    copy_entry(source, target, exclude, owner, &mut budget, false)
}

struct Budget {
    entries: usize,
    bytes: u64,
}

fn copy_entry(
    source: &Path,
    target: &Path,
    exclude: &[String],
    owner: Option<(u32, u32)>,
    budget: &mut Budget,
    count: bool,
) -> io::Result<()> {
    if count {
        budget.entries += 1;
    }
    if budget.entries > MAX_ENTRIES {
        return Err(io::Error::other(format!(
            "tree exceeds {MAX_ENTRIES} entries"
        )));
    }
    let meta = fs::symlink_metadata(source)?;
    if meta.is_dir() {
        fs::create_dir(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_text = name
                .to_str()
                .ok_or_else(|| io::Error::other("tree name is not UTF-8"))?;
            if exclude.iter().any(|pattern| {
                if let Some(suffix) = pattern.strip_prefix('*') {
                    name_text.ends_with(suffix)
                } else if let Some(prefix) = pattern.strip_suffix('*') {
                    name_text.starts_with(prefix)
                } else {
                    name_text == pattern
                }
            }) {
                continue;
            }
            copy_entry(
                &entry.path(),
                &target.join(name),
                exclude,
                owner,
                budget,
                true,
            )?;
        }
    } else if meta.is_file() {
        budget.bytes = budget
            .bytes
            .checked_add(meta.len())
            .ok_or_else(|| io::Error::other("tree size overflow"))?;
        if budget.bytes > 256 * 1024 * 1024 {
            return Err(io::Error::other("tree exceeds 256 MiB"));
        }
        fs::copy(source, target)?;
    } else if meta.file_type().is_symlink() {
        let link = fs::read_link(source)?;
        use std::os::unix::ffi::OsStrExt as _;
        if link.as_os_str().as_bytes().len() > 4096 {
            return Err(io::Error::other("tree link exceeds 4096 bytes"));
        }
        std::os::unix::fs::symlink(link, target)?;
    } else {
        return Err(io::Error::other("tree contains a special file"));
    }
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::lchown(target, Some(uid), Some(gid))?;
    }
    if !meta.file_type().is_symlink() {
        // Chown first: it can clear set-id bits.
        fs::set_permissions(
            target,
            fs::Permissions::from_mode(meta.permissions().mode()),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusions_prune_directories_and_links_are_never_followed() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("node_modules")).unwrap();
        fs::write(source.join("main.rs"), "source").unwrap();
        fs::write(source.join("state.tmp"), "temporary").unwrap();
        fs::write(source.join(".env.local"), "excluded").unwrap();
        // A special file in an excluded subtree must not be inspected.
        std::os::unix::net::UnixListener::bind(source.join("node_modules/socket")).unwrap();
        std::os::unix::fs::symlink("/outside", source.join("link")).unwrap();
        let target = temp.path().join("output");
        copy(
            &source,
            &target,
            &["node_modules".into(), "*.tmp".into(), ".env.*".into()],
            None,
        )
        .unwrap();
        assert_eq!(fs::read(target.join("main.rs")).unwrap(), b"source");
        assert_eq!(
            fs::read_link(target.join("link")).unwrap(),
            Path::new("/outside")
        );
        assert!(!target.join("node_modules").exists());
        assert!(!target.join("state.tmp").exists());
        assert!(!target.join(".env.local").exists());
    }

    #[test]
    fn root_paths_cannot_cross_symlinks_or_reserved_mounts() {
        let temp = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/tmp", temp.path().join("link")).unwrap();
        for path in [
            "/",
            "/job/project",
            "/proc/x",
            "/tmp/x",
            "/link/project",
            "/a/../b",
            "/a//b",
            "relative",
        ] {
            assert!(directory(temp.path(), path, true).is_err(), "{path}");
        }
        assert_eq!(
            directory(temp.path(), "/workspace", true).unwrap(),
            temp.path().join("workspace")
        );
    }
}
