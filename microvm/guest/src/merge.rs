//! Merge two immutable OverlayFS upper trees inside the guest.
//!
//! The base is the visible image plus profile layers. A whiteout is retained
//! when it hides a base entry; otherwise both the removed state entry and its
//! whiteout disappear. Opaque directories and file-to-directory replacements
//! retain the barrier hiding older layers. Redirect/metacopy layers are refused.

use std::collections::{BTreeSet, HashMap};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

/// Produce `output`, which must not exist, equivalent to upper over lower
/// over base. This reads guest-mounted filesystems, never host filesystems.
pub fn merge(base: &Path, lower: &Path, upper: &Path, output: &Path) -> io::Result<()> {
    merge_namespace(base, lower, upper, output, "trusted.overlay.")
}

fn merge_namespace(
    base: &Path,
    lower: &Path,
    upper: &Path,
    output: &Path,
    namespace: &str,
) -> io::Result<()> {
    for path in [base, lower, upper] {
        if !fs::symlink_metadata(path)?.is_dir() {
            return Err(io::Error::other("merge inputs must be real directories"));
        }
    }
    if fs::symlink_metadata(output).is_ok() {
        return Err(io::Error::other("merge output exists"));
    }
    let mut context = Merge {
        links: HashMap::new(),
        namespace,
    };
    context.entry(Some(base), Some(lower), Some(upper), output)
}

struct Merge<'a> {
    links: HashMap<(u64, u64), PathBuf>,
    namespace: &'a str,
}

impl Merge<'_> {
    fn entry(
        &mut self,
        base: Option<&Path>,
        lower: Option<&Path>,
        upper: Option<&Path>,
        output: &Path,
    ) -> io::Result<()> {
        let source = upper
            .or(lower)
            .ok_or_else(|| io::Error::other("missing merge entry"))?;
        let meta = fs::symlink_metadata(source)?;
        let attrs = self.attributes(source)?;
        let attr = |attrs: &[(Vec<u8>, Vec<u8>)], name: &str| -> Option<Vec<u8>> {
            attrs
                .iter()
                .find(|(key, _)| key == format!("{}{name}", self.namespace).as_bytes())
                .map(|(_, value)| value.clone())
        };
        let whiteout = (meta.file_type().is_char_device() && meta.rdev() == 0)
            || attr(&attrs, "whiteout").is_some();
        if whiteout {
            if base.is_some() {
                self.copy_node(source, output, &meta, &attrs)?;
            }
            return Ok(());
        }
        if !meta.is_dir() {
            return self.copy_node(source, output, &meta, &attrs);
        }

        let lower_meta = lower.map(fs::symlink_metadata).transpose()?;
        let lower_attrs = lower
            .filter(|_| lower_meta.as_ref().is_some_and(fs::Metadata::is_dir))
            .map(|path| self.attributes(path))
            .transpose()?
            .unwrap_or_default();
        let upper_opaque = upper.is_some() && attr(&attrs, "opaque").as_deref() == Some(b"y");
        let lower_opaque = attr(&lower_attrs, "opaque").as_deref() == Some(b"y");
        let lower_not_dir = lower_meta.as_ref().is_some_and(|m| !m.is_dir());
        let opaque = upper_opaque || lower_opaque || (upper.is_some() && lower_not_dir);
        let lower = lower.filter(|_| !upper_opaque && !lower_not_dir);
        let base =
            base.filter(|path| !opaque && fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()));
        fs::create_dir(output)?;
        let mut names = BTreeSet::new();
        for directory in [lower, upper].into_iter().flatten() {
            for entry in fs::read_dir(directory)? {
                names.insert(entry?.file_name());
            }
        }
        let mut regular_whiteouts = false;
        for name in names {
            let existing = |parent: Option<&Path>| -> io::Result<Option<PathBuf>> {
                let Some(path) = parent.map(|p| p.join(&name)) else {
                    return Ok(None);
                };
                match fs::symlink_metadata(&path) {
                    Ok(_) => Ok(Some(path)),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e),
                }
            };
            let child = output.join(&name);
            self.entry(
                existing(base)?.as_deref(),
                existing(lower)?.as_deref(),
                existing(upper)?.as_deref(),
                &child,
            )?;
            if fs::symlink_metadata(&child).is_ok_and(|m| m.is_file()) {
                regular_whiteouts |= attributes(&child)?
                    .iter()
                    .any(|(key, _)| key == format!("{}whiteout", self.namespace).as_bytes());
            }
        }
        metadata(source, output, &meta, &attrs)?;
        if opaque || regular_whiteouts {
            set_attribute(
                output,
                format!("{}opaque", self.namespace).as_bytes(),
                if opaque { b"y" } else { b"x" },
            )?;
        }
        Ok(())
    }

    fn attributes(&self, path: &Path) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut attrs = attributes(path)?;
        for (name, _) in &attrs {
            if let Some(kind) = name.strip_prefix(self.namespace.as_bytes())
                && ![b"opaque".as_slice(), b"whiteout", b"impure", b"origin"].contains(&kind)
            {
                return Err(io::Error::other(format!(
                    "unsupported overlay attribute {}",
                    String::from_utf8_lossy(name)
                )));
            }
        }
        // These are copy-up inode bookkeeping, not file metadata. File handles
        // from the source filesystem are invalid in the new filesystem. The
        // supported runtime uses index=off, redirect_dir=off, metacopy=off.
        attrs.retain(|(name, _)| {
            !matches!(
                name.strip_prefix(self.namespace.as_bytes()),
                Some(b"impure" | b"origin")
            )
        });
        Ok(attrs)
    }

    fn copy_node(
        &mut self,
        source: &Path,
        output: &Path,
        meta: &fs::Metadata,
        attrs: &[(Vec<u8>, Vec<u8>)],
    ) -> io::Result<()> {
        if meta.is_file() {
            let identity = (meta.dev(), meta.ino());
            if let Some(first) = self.links.get(&identity) {
                fs::hard_link(first, output)?;
            } else {
                fs::copy(source, output)?;
                if meta.nlink() > 1 {
                    self.links.insert(identity, output.into());
                }
            }
        } else if meta.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(source)?, output)?;
        } else if meta.file_type().is_char_device()
            || meta.file_type().is_block_device()
            || meta.file_type().is_fifo()
        {
            let path = cpath(output)?;
            check(unsafe { libc::mknod(path.as_ptr(), meta.mode(), meta.rdev()) })?;
        } else {
            return Err(io::Error::other(
                "a live socket cannot be checked into a state",
            ));
        }
        metadata(source, output, meta, attrs)
    }
}

fn metadata(
    _source: &Path,
    output: &Path,
    meta: &fs::Metadata,
    attrs: &[(Vec<u8>, Vec<u8>)],
) -> io::Result<()> {
    std::os::unix::fs::lchown(output, Some(meta.uid()), Some(meta.gid()))?;
    if !meta.file_type().is_symlink() {
        fs::set_permissions(output, fs::Permissions::from_mode(meta.mode()))?;
    }
    for (key, value) in attrs {
        set_attribute(output, key, value)?;
    }
    let times = [
        libc::timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec(),
        },
        libc::timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec(),
        },
    ];
    let output = cpath(output)?;
    check(unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            output.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
}

fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn attributes(path: &Path) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let path = cpath(path)?;
    let size = unsafe { libc::llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    if size > 65536 {
        return Err(io::Error::other("attribute list exceeds 64 KiB"));
    }
    let mut names = vec![0u8; size as usize];
    if size > 0
        && unsafe { libc::llistxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len()) }
            != size
    {
        return Err(io::Error::last_os_error());
    }
    let mut attrs = Vec::new();
    for name in names.split(|c| *c == 0).filter(|n| !n.is_empty()) {
        let key = CString::new(name).map_err(io::Error::other)?;
        let size = unsafe { libc::lgetxattr(path.as_ptr(), key.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        if size > 65536 {
            return Err(io::Error::other("attribute exceeds 64 KiB"));
        }
        let mut value = vec![0; size as usize];
        if unsafe {
            libc::lgetxattr(
                path.as_ptr(),
                key.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        } != size
        {
            return Err(io::Error::last_os_error());
        }
        attrs.push((name.to_vec(), value));
    }
    Ok(attrs)
}

fn set_attribute(path: &Path, key: &[u8], value: &[u8]) -> io::Result<()> {
    let path = cpath(path)?;
    let key = CString::new(key).map_err(io::Error::other)?;
    check(unsafe {
        libc::lsetxattr(
            path.as_ptr(),
            key.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let paths = ["base", "lower", "upper", "output"].map(|n| temp.path().join(n));
        for p in &paths[..3] {
            fs::create_dir(p).unwrap();
        }
        let [base, lower, upper, output] = paths;
        (temp, base, lower, upper, output)
    }

    fn write(top: &Path, name: &str, text: &str) {
        let path = top.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn opaque(path: &Path) {
        set_attribute(path, b"user.overlay.opaque", b"y").unwrap();
    }

    #[test]
    fn whiteouts_hide_base_entries_but_remove_state_only_entries_entirely() {
        let (_temp, base, lower, upper, out) = roots();
        write(&base, "base-file", "original");
        write(&lower, "state-only", "created later");
        for name in ["base-file", "state-only"] {
            write(&upper, name, "");
            set_attribute(&upper.join(name), b"user.overlay.whiteout", b"").unwrap();
        }
        merge_namespace(&base, &lower, &upper, &out, "user.overlay.").unwrap();
        assert!(out.join("base-file").is_file());
        assert!(!out.join("state-only").exists());
        assert!(
            attributes(&out.join("base-file"))
                .unwrap()
                .iter()
                .any(|(k, _)| k == b"user.overlay.whiteout")
        );
    }

    #[test]
    fn an_opaque_lower_directory_stays_opaque_after_an_upper_directory_merges() {
        let (_temp, base, lower, upper, out) = roots();
        write(&base, "dir/hidden", "hidden");
        write(&lower, "dir/lower", "lower");
        opaque(&lower.join("dir"));
        write(&upper, "dir/upper", "upper");
        merge_namespace(&base, &lower, &upper, &out, "user.overlay.").unwrap();
        assert!(out.join("dir/lower").is_file());
        assert!(out.join("dir/upper").is_file());
        assert!(
            attributes(&out.join("dir"))
                .unwrap()
                .iter()
                .any(|(k, v)| k == b"user.overlay.opaque" && v == b"y")
        );
    }

    #[test]
    fn an_opaque_upper_directory_and_a_file_to_directory_replacement_hide_older_children() {
        let (_temp, base, lower, upper, out) = roots();
        write(&base, "replaced/hidden", "hidden");
        write(&lower, "replaced", "was a file");
        write(&lower, "opaque/old", "old");
        write(&upper, "replaced/new", "new");
        write(&upper, "opaque/new", "new");
        opaque(&upper.join("opaque"));
        merge_namespace(&base, &lower, &upper, &out, "user.overlay.").unwrap();
        assert!(!out.join("opaque/old").exists());
        for name in ["opaque", "replaced"] {
            assert!(out.join(name).join("new").is_file());
            assert!(
                attributes(&out.join(name))
                    .unwrap()
                    .iter()
                    .any(|(k, v)| k == b"user.overlay.opaque" && v == b"y")
            );
        }
    }

    #[test]
    fn content_links_modes_and_user_attributes_survive() {
        let (_temp, base, lower, upper, out) = roots();
        write(&lower, "old", "lower");
        write(&upper, "one", "upper bytes");
        fs::hard_link(upper.join("one"), upper.join("two")).unwrap();
        fs::set_permissions(upper.join("one"), fs::Permissions::from_mode(0o4755)).unwrap();
        set_attribute(&upper.join("one"), b"user.test", b"kept").unwrap();
        std::os::unix::fs::symlink("/outside", upper.join("link")).unwrap();
        merge(&base, &lower, &upper, &out).unwrap();
        assert_eq!(fs::read(out.join("one")).unwrap(), b"upper bytes");
        let one = fs::symlink_metadata(out.join("one")).unwrap();
        let two = fs::symlink_metadata(out.join("two")).unwrap();
        assert_eq!(one.ino(), two.ino());
        assert_eq!(one.mode() & 0o7777, 0o4755);
        assert_eq!(
            fs::read_link(out.join("link")).unwrap(),
            Path::new("/outside")
        );
        assert!(
            attributes(&out.join("one"))
                .unwrap()
                .iter()
                .any(|(k, v)| k == b"user.test" && v == b"kept")
        );
    }

    #[test]
    fn metadata_only_and_redirect_layers_fail_instead_of_silently_losing_data() {
        for name in ["user.overlay.redirect", "user.overlay.metacopy"] {
            let (_temp, base, lower, upper, out) = roots();
            write(&upper, "file", "");
            set_attribute(&upper.join("file"), name.as_bytes(), b"unsupported").unwrap();
            assert!(merge_namespace(&base, &lower, &upper, &out, "user.overlay.").is_err());
        }
    }
    #[test]
    fn inode_bookkeeping_is_removed_and_hidden_lower_redirects_are_rejected() {
        let (_temp, base, lower, upper, out) = roots();
        write(&lower, "dir/file", "value");
        write(&upper, "dir/new", "new");
        set_attribute(&upper.join("dir"), b"user.overlay.impure", b"y").unwrap();
        set_attribute(
            &upper.join("dir/new"),
            b"user.overlay.origin",
            b"old handle",
        )
        .unwrap();
        merge_namespace(&base, &lower, &upper, &out, "user.overlay.").unwrap();
        assert!(attributes(&out.join("dir")).unwrap().is_empty());
        assert!(attributes(&out.join("dir/new")).unwrap().is_empty());
        set_attribute(&lower.join("dir"), b"user.overlay.redirect", b"/other").unwrap();
        assert!(
            merge_namespace(
                &base,
                &lower,
                &upper,
                &out.with_file_name("rejected"),
                "user.overlay."
            )
            .is_err()
        );
    }
    #[test]
    fn an_unchanged_opaque_directory_keeps_its_children_on_the_next_merge() {
        let (_temp, base, lower, upper, out) = roots();
        write(&base, "dir/hidden", "base");
        write(&lower, "dir/kept", "state");
        opaque(&lower.join("dir"));
        merge_namespace(&base, &lower, &upper, &out, "user.overlay.").unwrap();
        assert_eq!(fs::read(out.join("dir/kept")).unwrap(), b"state");
        assert!(!out.join("dir/hidden").exists());
    }
}
