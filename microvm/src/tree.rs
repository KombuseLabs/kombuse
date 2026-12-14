//! A directory given to a run: identified by a digest, frozen into a copy
//! the run owns, and never followed through a link.
//!
//! Every directory is opened relative to its parent's descriptor with
//! `O_NOFOLLOW`, from `/` down, so a link on the way to the tree is an error
//! and not a detour. A tree holds directories, regular files (each read once,
//! whatever other names it has) and symbolic links, kept as links and never
//! followed, with their permission bits as they are (set-id and sticky bits
//! included), within [`MAX_ENTRIES`], [`MAX_BYTES`], [`MAX_PATH`] and
//! [`MAX_DEPTH`]. Names are UTF-8 without NUL; anything else a name may hold,
//! a newline say, is kept.
//!
//! The digest is the one [`digest_dir`] computes: per file, in byte order of
//! the names within each directory, depth first, the path, a NUL, `x:` or
//! `-:` for the executable bit, the file's SHA-256 and a newline; the
//! SHA-256 of all of it. Empty directories do not count.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsString};
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{At as _, Error, Result};
use crate::hash::{self, Sha256};

/// The most bytes all files of a tree may hold together.
pub const MAX_BYTES: usize = 256 * 1024 * 1024;
/// The most entries, directories and files, a tree may hold.
pub const MAX_ENTRIES: usize = 65_536;
/// The longest target a link in a tree may have, in bytes.
pub const MAX_LINK: usize = 4096;
/// The longest relative path in a tree, in bytes.
pub const MAX_PATH: usize = 1024;
/// The most components a relative path in a tree may have.
pub const MAX_DEPTH: usize = 32;

/// A directory and the digest it must have when a run takes it.
///
/// The directory is expected to hold still: it is read, not mounted, and a
/// change between [`identify`] and [`TreeSource::freeze`] is refused.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TreeSource {
    /// An absolute directory path without symbolic links.
    pub source: PathBuf,
    /// The tree's digest (see the module documentation).
    pub sha256: String,
}

/// What an entry of a tree is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link, kept as a link and never followed.
    Link,
}

/// One directory or regular file of a tree, with its permissions made
/// uniform.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TreeRecord {
    /// The relative path, UTF-8, `/` between components.
    pub path: String,
    /// A file or a directory.
    pub kind: Kind,
    /// The file's length; 0 for a directory.
    pub bytes: usize,
    /// The permission bits, set-id and sticky bits included; 0777 for a
    /// link.
    pub mode: u32,
    /// A file's SHA-256; absent for a directory and a link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// A link's target, as it is written; absent for anything else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// An entry with its bytes, as read from a source.
pub(crate) struct Entry {
    pub(crate) record: TreeRecord,
    pub(crate) data: Vec<u8>,
}

/// The digest and identity of the directory at `source`, an absolute path:
/// what [`TreeSource::freeze`] then requires it still to be.
pub fn identify(source: &Path) -> Result<TreeSource> {
    let entries = read(source)?;
    Ok(TreeSource {
        source: source.to_owned(),
        sha256: digest(&entries),
    })
}

impl TreeSource {
    /// Copies the tree to `target`, a new directory, after checking that it
    /// still has its digest; returns the copy's identity. The copy's files
    /// are written once and flushed, so runs started from it see the same
    /// bytes whatever happens to the source afterwards.
    pub fn freeze(&self, target: &Path) -> Result<TreeSource> {
        let entries = self.snapshot()?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(target)
            .at(target)?;
        materialize_into(&entries, target)?;
        // The root keeps its mode too, set last, as every directory's is.
        let root = open_absolute_dir(&self.source)?
            .metadata()
            .at(&self.source)?
            .mode()
            & 0o7777;
        std::fs::set_permissions(target, Permissions::from_mode(root)).at(target)?;
        if let Some(parent) = target.parent() {
            open_absolute_dir(parent)?.sync_all().at(parent)?;
        }
        Ok(TreeSource {
            source: target.to_owned(),
            sha256: self.sha256.clone(),
        })
    }

    /// The records of the tree as it is now, after checking that it still
    /// has its digest.
    pub fn records(&self) -> Result<Vec<TreeRecord>> {
        Ok(self.snapshot()?.into_iter().map(|e| e.record).collect())
    }

    /// Every entry with its bytes, read once, in digest order, after
    /// checking the digest.
    pub(crate) fn snapshot(&self) -> Result<Vec<Entry>> {
        let entries = read(&self.source)?;
        let actual = digest(&entries);
        if actual != self.sha256 {
            return Err(Error::Checksum {
                what: format!("the tree {}", self.source.display()),
                expected: self.sha256.clone(),
                actual,
            });
        }
        Ok(entries)
    }
}

/// Copies the directory at `source`, as it is now, to the new directory
/// `target`, and returns its records and digest: how a run hands back a
/// tree that lives on the host. Bounds and refusals as for [`identify`].
#[cfg(any(test, feature = "fake"))]
pub(crate) fn export(source: &Path, target: &Path) -> Result<(Vec<TreeRecord>, String)> {
    let identity = identify(source)?;
    let entries = identity.snapshot()?;
    identity.freeze(target)?;
    Ok((
        entries.into_iter().map(|e| e.record).collect(),
        identity.sha256,
    ))
}

/// The digest of the directory at `dir`, as other tools compute it for a
/// tree: like [`identify`], but it also takes symbolic links (their target,
/// as `link:<target>`), special files' paths are not refused, and nothing is
/// bounded. For a tree [`identify`] accepts, both agree.
pub fn digest_dir(dir: &Path) -> io::Result<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
        let mut entries: Vec<std::fs::DirEntry> =
            std::fs::read_dir(dir)?.collect::<io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                walk(root, &path, out)?;
            } else {
                out.push(
                    path.strip_prefix(root)
                        .expect("below the root")
                        .to_path_buf(),
                );
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files)?;
    let mut manifest = Vec::new();
    for rel in files {
        let path = dir.join(&rel);
        let meta = std::fs::symlink_metadata(&path)?;
        manifest.extend_from_slice(rel.as_os_str().as_bytes());
        manifest.push(0);
        if meta.file_type().is_symlink() {
            manifest.extend_from_slice(b"link:");
            for &byte in std::fs::read_link(&path)?.as_os_str().as_bytes() {
                match byte {
                    b'\\' => manifest.extend_from_slice(b"\\\\"),
                    b'\n' => manifest.extend_from_slice(b"\\n"),
                    _ => manifest.push(byte),
                }
            }
        } else {
            let exec = meta.permissions().mode() & 0o111 != 0;
            manifest.extend_from_slice(if exec { b"x:" } else { b"-:" });
            manifest.extend_from_slice(hash::sha256_bytes(&std::fs::read(&path)?).as_bytes());
        }
        manifest.push(b'\n');
    }
    Ok(hash::sha256_bytes(&manifest))
}

fn refused(message: &str) -> Error {
    Error::refused(message)
}

fn read(source: &Path) -> Result<Vec<Entry>> {
    let directory = open_absolute_dir(source)?;
    let mut entries = Vec::new();
    walk(&directory, source, "", &mut entries, &mut 0)?;
    validate(&mut entries)?;
    Ok(entries)
}

fn cstring(bytes: &[u8]) -> Result<CString> {
    CString::new(bytes).map_err(|_| refused("a path holds a NUL byte"))
}

/// Whether `path` is a relative path a tree may hold.
pub(crate) fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH
        && !path.contains('\0')
        && path.split('/').count() <= MAX_DEPTH
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}

/// Opens `name` in the directory `parent` without following a link.
pub(crate) fn open_at(parent: &File, name: &[u8], directory: bool) -> io::Result<File> {
    let name = CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let flags = libc::O_RDONLY
        | libc::O_CLOEXEC
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    // SAFETY: the directory descriptor and the NUL-terminated name are live.
    // A returned descriptor is owned by exactly one File.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

/// Opens the absolute directory `path` component by component from `/`,
/// following no link on the way.
pub(crate) fn open_absolute_dir(path: &Path) -> Result<File> {
    if !path.is_absolute() {
        return Err(Error::refused(format!(
            "{}: must be an absolute directory path",
            path.display()
        )));
    }
    let mut current = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/")
        .at(Path::new("/"))?;
    for component in path.components() {
        match component {
            Component::RootDir => (),
            Component::Normal(name) => {
                current = open_at(&current, name.as_bytes(), true).at(path)?;
            }
            _ => {
                return Err(Error::refused(format!(
                    "{}: must not hold . or .. components",
                    path.display()
                )));
            }
        }
    }
    Ok(current)
}

struct Directory(*mut libc::DIR);

impl Drop for Directory {
    fn drop(&mut self) {
        // SAFETY: fdopendir returned this stream, and it is closed once.
        unsafe {
            libc::closedir(self.0);
        }
    }
}

/// The names in `directory`, sorted by bytes, without `.` and `..`.
fn names(directory: &File) -> io::Result<Vec<OsString>> {
    // A description of its own, so that reading does not move the offset of
    // the caller's.
    let fd = open_at(directory, b".", true)?.into_raw_fd();
    // SAFETY: fd is an open directory descriptor this function owns; on
    // success the stream owns it, on failure it is closed here.
    let ptr = unsafe { libc::fdopendir(fd) };
    if ptr.is_null() {
        unsafe {
            libc::close(fd);
        }
        return Err(io::Error::last_os_error());
    }
    let stream = Directory(ptr);
    let mut result = Vec::new();
    loop {
        // readdir signals an error only through errno, so it is cleared first.
        #[cfg(target_os = "linux")]
        unsafe {
            *libc::__errno_location() = 0;
        }
        #[cfg(target_os = "macos")]
        unsafe {
            *libc::__error() = 0;
        }
        // SAFETY: the stream is open until `stream` is dropped.
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error().unwrap_or(0) != 0 {
                return Err(error);
            }
            break;
        }
        // SAFETY: d_name of a live entry is NUL-terminated.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        if result.len() == MAX_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the tree has too many entries",
            ));
        }
        result.push(OsString::from_vec(name.to_vec()));
    }
    result.sort();
    Ok(result)
}

fn walk(
    directory: &File,
    root: &Path,
    prefix: &str,
    entries: &mut Vec<Entry>,
    total: &mut usize,
) -> Result<()> {
    let here = root.join(prefix);
    for name in names(directory).at(&here)? {
        let name = name
            .to_str()
            .ok_or_else(|| Error::refused(format!("{}: a name is not UTF-8", here.display())))?;
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        if !safe_path(&path) || entries.len() == MAX_ENTRIES {
            return Err(Error::refused(format!(
                "{path:?}: the path or the number of entries is over the tree's bounds"
            )));
        }
        let at = root.join(&path);
        if let Some(target) = link_target(directory, name.as_bytes()).at(&at)? {
            let target = String::from_utf8(target)
                .map_err(|_| Error::refused(format!("{path:?}: a link's target is not UTF-8")))?;
            entries.push(Entry {
                record: TreeRecord {
                    path,
                    kind: Kind::Link,
                    bytes: 0,
                    mode: 0o777,
                    sha256: None,
                    target: Some(target),
                },
                data: Vec::new(),
            });
            continue;
        }
        let mut file = open_at(directory, name.as_bytes(), false).at(&at)?;
        let meta = file.metadata().at(&at)?;
        if meta.is_dir() {
            entries.push(Entry {
                record: TreeRecord {
                    path: path.clone(),
                    kind: Kind::Directory,
                    bytes: 0,
                    mode: meta.mode() & 0o7777,
                    sha256: None,
                    target: None,
                },
                data: Vec::new(),
            });
            walk(&file, root, &path, entries, total)?;
        } else if meta.is_file() {
            let available = MAX_BYTES - *total;
            if meta.len() > available as u64 {
                return Err(refused("the tree is over its payload bound"));
            }
            let mut data = Vec::new();
            (&mut file)
                .take(available as u64 + 1)
                .read_to_end(&mut data)
                .at(&at)?;
            if data.len() > available || data.len() as u64 != meta.len() {
                return Err(Error::refused(format!(
                    "{path:?}: changed size while it was read, or is over the payload bound"
                )));
            }
            *total += data.len();
            entries.push(Entry {
                record: TreeRecord {
                    path,
                    kind: Kind::File,
                    bytes: data.len(),
                    mode: meta.mode() & 0o7777,
                    sha256: Some(hash::sha256_bytes(&data)),
                    target: None,
                },
                data,
            });
        } else {
            return Err(Error::refused(format!(
                "{path:?}: a tree holds only directories, regular files and symbolic links"
            )));
        }
    }
    Ok(())
}

/// Checks a tree's entries as a whole and puts them in digest order: safe
/// paths, no duplicates even when case is ignored, every parent a directory,
/// the bounds kept.
pub(crate) fn validate(entries: &mut [Entry]) -> Result<()> {
    if entries.len() > MAX_ENTRIES {
        return Err(refused("the tree has too many entries"));
    }
    let mut paths = BTreeMap::new();
    let mut total = 0usize;
    for e in entries.iter() {
        let r = &e.record;
        if !safe_path(&r.path) || paths.insert(r.path.as_str(), r.kind).is_some() {
            return Err(Error::refused(format!(
                "{:?}: an unsafe path, or one that is there twice when case is ignored",
                r.path
            )));
        }
        match r.kind {
            Kind::Directory if r.mode <= 0o7777 && e.data.is_empty() && r.bytes == 0 => (),
            Kind::Link
                if r.mode == 0o777
                    && e.data.is_empty()
                    && r.bytes == 0
                    && r.sha256.is_none()
                    && r.target.as_ref().is_some_and(|t| {
                        !t.is_empty() && t.len() <= MAX_LINK && !t.contains('\0')
                    }) => {}
            Kind::File if r.mode <= 0o7777 && r.bytes == e.data.len() => {
                total = total
                    .checked_add(r.bytes)
                    .filter(|&t| t <= MAX_BYTES)
                    .ok_or_else(|| refused("the tree is over its payload bound"))?;
            }
            _ => {
                return Err(Error::refused(format!(
                    "{:?}: a mode or size its kind does not take",
                    r.path
                )));
            }
        }
    }
    for path in paths.keys() {
        let mut parent = *path;
        while let Some((prefix, _)) = parent.rsplit_once('/') {
            if paths.get(prefix) != Some(&Kind::Directory) {
                return Err(Error::refused(format!(
                    "{path:?}: its parent {prefix:?} is missing or not a directory"
                )));
            }
            parent = prefix;
        }
    }
    // Component by component, as the digest walks: sorting whole strings
    // would put `a-c` before `a/b`.
    entries.sort_by(|a, b| a.record.path.split('/').cmp(b.record.path.split('/')));
    Ok(())
}

/// The digest of entries in digest order.
pub(crate) fn digest(entries: &[Entry]) -> String {
    let mut hash = Sha256::new();
    for e in entries.iter().filter(|e| e.record.kind != Kind::Directory) {
        hash.update(e.record.path.as_bytes());
        hash.update(&[0]);
        if e.record.kind == Kind::Link {
            hash.update(b"link:");
            for &byte in e.record.target.as_deref().unwrap_or_default().as_bytes() {
                match byte {
                    b'\\' => hash.update(b"\\\\"),
                    b'\n' => hash.update(b"\\n"),
                    _ => hash.update(&[byte]),
                }
            }
        } else {
            hash.update(if e.record.mode & 0o111 != 0 {
                b"x:"
            } else {
                b"-:"
            });
            hash.update(e.record.sha256.as_deref().unwrap_or_default().as_bytes());
        }
        hash.update(b"\n");
    }
    hash.finish()
}

/// The target of `name` in `directory` when it is a symbolic link; `None`
/// when it is anything else. The link is read, never followed.
fn link_target(directory: &File, name: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let name = CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: a zeroed stat is a valid buffer for fstatat to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: live descriptor, NUL-terminated name, and a buffer of the size
    // fstatat writes.
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            &raw mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFLNK {
        return Ok(None);
    }
    let mut buffer = vec![0u8; MAX_LINK + 1];
    // SAFETY: the buffer's length is passed; readlinkat writes no more.
    let read = unsafe {
        libc::readlinkat(
            directory.as_raw_fd(),
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    let read = read as usize;
    if read > MAX_LINK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a link's target is too long",
        ));
    }
    buffer.truncate(read);
    Ok(Some(buffer))
}

fn parent_handle(root: &File, path: &str) -> Result<(File, CString)> {
    let mut parent = root.try_clone().at(Path::new(path))?;
    let mut components = path.split('/').peekable();
    while let Some(part) = components.next() {
        if components.peek().is_none() {
            return Ok((parent, cstring(part.as_bytes())?));
        }
        parent = open_at(&parent, part.as_bytes(), true).at(Path::new(path))?;
    }
    Err(refused("an empty path"))
}

/// Writes `entries`, in digest order, into the existing empty directory
/// `target`: directories first 0700, then given 0755 from the deepest up, so
/// nothing is reachable half-written through a permission.
pub(crate) fn materialize_into(entries: &[Entry], target: &Path) -> Result<()> {
    let root = open_absolute_dir(target)?;
    for entry in entries {
        let at = target.join(&entry.record.path);
        let (parent, name) = parent_handle(&root, &entry.record.path)?;
        if entry.record.kind == Kind::Directory {
            // SAFETY: the parent descriptor and the name are live.
            if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                return Err(io::Error::last_os_error()).at(&at);
            }
        } else if entry.record.kind == Kind::Link {
            let target = cstring(
                entry
                    .record
                    .target
                    .as_deref()
                    .unwrap_or_default()
                    .as_bytes(),
            )?;
            // SAFETY: the target, the parent descriptor and the name are
            // live; a link is made, nothing is followed.
            if unsafe { libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error()).at(&at);
            }
        } else {
            // SAFETY: as above; a returned descriptor is owned by one File.
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error()).at(&at);
            }
            let mut file = unsafe { File::from_raw_fd(fd) };
            file.write_all(&entry.data).at(&at)?;
            file.set_permissions(Permissions::from_mode(entry.record.mode))
                .at(&at)?;
            file.sync_all().at(&at)?;
        }
    }
    for entry in entries
        .iter()
        .rev()
        .filter(|e| e.record.kind == Kind::Directory)
    {
        let at = target.join(&entry.record.path);
        let (parent, name) = parent_handle(&root, &entry.record.path)?;
        let directory = open_at(&parent, name.as_bytes(), true).at(&at)?;
        directory
            .set_permissions(Permissions::from_mode(entry.record.mode))
            .at(&at)?;
        directory.sync_all().at(&at)?;
    }
    root.sync_all().at(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(temp.path()).unwrap();
        (temp, path)
    }

    fn source(path: &Path) -> TreeSource {
        TreeSource {
            source: path.to_path_buf(),
            sha256: digest_dir(path).unwrap(),
        }
    }

    fn mkfifo(path: &Path) {
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the live C string names a fresh fixture entry.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    #[test]
    fn identity_agrees_with_the_digest_and_refuses_special_files() {
        let (_temp, d) = dir();
        std::fs::write(d.join("file"), b"fixture").unwrap();
        assert_eq!(identify(&d).unwrap().sha256, digest_dir(&d).unwrap());
        std::os::unix::fs::symlink("file", d.join("link")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd\\odd\nname", d.join("odd")).unwrap();
        assert_eq!(identify(&d).unwrap().sha256, digest_dir(&d).unwrap());
        mkfifo(&d.join("fifo"));
        assert!(identify(&d).is_err());
    }

    #[test]
    fn a_link_is_frozen_as_a_link_and_never_followed() {
        let (_temp, d) = dir();
        let input = d.join("source");
        std::fs::create_dir_all(input.join("sub")).unwrap();
        std::fs::write(d.join("outside"), b"the host's").unwrap();
        std::os::unix::fs::symlink(d.join("outside"), input.join("sub/out")).unwrap();
        std::os::unix::fs::symlink("../sub", input.join("sub/loop")).unwrap();
        let request = source(&input);
        let records = request.records().unwrap();
        let link = records.iter().find(|r| r.path == "sub/out").unwrap();
        assert_eq!(link.kind, Kind::Link);
        assert_eq!(
            link.target.as_deref(),
            Some(d.join("outside").to_str().unwrap())
        );
        let frozen = request.freeze(&d.join("frozen")).unwrap();
        assert_eq!(digest_dir(&d.join("frozen")).unwrap(), request.sha256);
        assert_eq!(frozen.sha256, request.sha256);
        let meta = std::fs::symlink_metadata(d.join("frozen/sub/out")).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(d.join("frozen/sub/loop")).unwrap(),
            Path::new("../sub")
        );
        assert_eq!(std::fs::read(d.join("outside")).unwrap(), b"the host's");
    }

    #[test]
    fn a_frozen_copy_keeps_bytes_modes_and_empty_directories() {
        let (_temp, d) = dir();
        let input = d.join("source");
        std::fs::create_dir_all(input.join("a/empty")).unwrap();
        std::fs::write(input.join("a/b"), b"binary\0\xff").unwrap();
        std::fs::write(input.join("a-c"), b"#!/bin/fixture\n").unwrap();
        std::fs::set_permissions(input.join("a-c"), Permissions::from_mode(0o4755)).unwrap();
        std::fs::set_permissions(input.join("a/b"), Permissions::from_mode(0o640)).unwrap();
        std::fs::set_permissions(input.join("a"), Permissions::from_mode(0o1750)).unwrap();
        let request = source(&input);
        let entries = request.snapshot().unwrap();
        assert_eq!(digest(&entries), request.sha256);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.record.path.as_str())
                .collect::<Vec<_>>(),
            ["a", "a/b", "a/empty", "a-c"]
        );
        let frozen = request.freeze(&d.join("frozen")).unwrap();
        std::fs::write(input.join("a/b"), b"changed source").unwrap();
        assert_eq!(frozen.sha256, request.sha256);
        assert_eq!(digest_dir(&d.join("frozen")).unwrap(), request.sha256);
        assert_eq!(identify(&d.join("frozen")).unwrap(), frozen);
        assert_eq!(
            std::fs::read(d.join("frozen/a/b")).unwrap(),
            b"binary\0\xff"
        );
        assert!(d.join("frozen/a/empty").is_dir());
        let mode = |p: &str| std::fs::metadata(d.join(p)).unwrap().mode() & 0o7777;
        assert_eq!(mode("frozen/a-c"), 0o4755);
        assert_eq!(mode("frozen/a/b"), 0o640);
        assert_eq!(mode("frozen/a"), 0o1750);
        assert_eq!(mode("frozen"), mode("source"));
        assert!(request.freeze(&d.join("frozen")).is_err());
    }

    #[test]
    fn refuses_a_link_on_the_way_special_files_and_a_changed_tree() {
        let (_temp, d) = dir();
        let input = d.join("source");
        std::fs::create_dir(&input).unwrap();
        std::fs::write(input.join("a"), b"a").unwrap();
        let good = source(&input);
        let mut bad = good.clone();
        bad.sha256 = "0".repeat(64);
        assert!(matches!(bad.snapshot(), Err(Error::Checksum { .. })));
        assert!(bad.freeze(&d.join("never")).is_err());
        assert!(!d.join("never").exists());
        std::os::unix::fs::symlink(&input, d.join("link")).unwrap();
        let mut bad = good.clone();
        bad.source = d.join("link");
        // A link on the way to the tree is refused; one in it is kept.
        assert!(bad.snapshot().is_err());
        // A second name of a file, and names that differ only in case, are
        // what a repository may hold: each is read and frozen as it is. A
        // file system that folds case (macOS' default) holds only one of
        // two such names, so there is nothing to tell apart there.
        std::fs::hard_link(input.join("a"), input.join("hard")).unwrap();
        let folds_case = input.join("A").exists();
        if !folds_case {
            std::fs::write(input.join("A"), b"b").unwrap();
        }
        let both = source(&input);
        both.freeze(&d.join("frozen")).unwrap();
        assert_eq!(std::fs::read(d.join("frozen/hard")).unwrap(), b"a");
        std::fs::remove_file(input.join("hard")).unwrap();
        if !folds_case {
            assert_eq!(std::fs::read(d.join("frozen/A")).unwrap(), b"b");
            std::fs::remove_file(input.join("A")).unwrap();
        }
        mkfifo(&input.join("fifo"));
        assert!(good.snapshot().is_err());
        assert!(identify(Path::new("relative")).is_err());
    }

    #[test]
    fn unsafe_paths_and_a_file_as_a_parent_are_refused() {
        for path in ["", "/a", "a/", "a//b", ".", "..", "a/../b", "a\0b"] {
            assert!(!safe_path(path), "{path:?}");
        }
        assert!(!safe_path(&["a"; 33].join("/")));
        for path in ["src/café.txt", "a\\b", "a:b", "with\nnewline"] {
            assert!(safe_path(path), "{path:?}");
        }
        let file = |path: &str| Entry {
            record: TreeRecord {
                path: path.into(),
                kind: Kind::File,
                bytes: 1,
                mode: 0o644,
                sha256: Some(hash::sha256_bytes(b"x")),
                target: None,
            },
            data: vec![b'x'],
        };
        assert!(validate(&mut [file("a/b")]).is_err());
        assert!(validate(&mut [file("a"), file("a/b")]).is_err());
        assert!(validate(&mut [file("a")]).is_ok());
        let mut setuid = file("a");
        setuid.record.mode = 0o4755;
        assert!(validate(&mut [setuid]).is_ok());
        let mut file_type = file("a");
        file_type.record.mode = 0o100_644;
        assert!(validate(&mut [file_type]).is_err());
    }

    #[test]
    fn a_tree_over_the_payload_bound_is_refused_without_reading_it() {
        let (_temp, d) = dir();
        File::create(d.join("large"))
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        let error = identify(&d).err().unwrap();
        assert!(error.to_string().contains("payload bound"), "{error}");
    }

    #[test]
    fn records_read_and_write_as_json_with_lowercase_kinds() {
        let record = TreeRecord {
            path: "a".into(),
            kind: Kind::Directory,
            bytes: 0,
            mode: 0o755,
            sha256: None,
            target: None,
        };
        let json = serde_json::to_string(&record).unwrap();
        assert_eq!(
            json,
            r#"{"path":"a","kind":"directory","bytes":0,"mode":493}"#
        );
        assert_eq!(serde_json::from_str::<TreeRecord>(&json).unwrap(), record);
    }

    fn digest_of(build: impl FnOnce(&Path)) -> String {
        let (_temp, d) = dir();
        build(&d);
        digest_dir(&d).unwrap()
    }

    // Shared canonical test vectors for tree digests.
    #[test]
    fn the_digest_agrees_with_the_shared_vectors() {
        assert_eq!(
            digest_of(|d| std::fs::write(d.join("a.txt"), "hello\n").unwrap()),
            "2173f24c0000669c3eacc15203b94ab9ee39be281c7dabb1f3adabff832fc2af"
        );
        assert_eq!(
            digest_of(|d| {
                let p = d.join("run.sh");
                std::fs::write(&p, "#!/bin/sh\necho hi\n").unwrap();
                std::fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
            }),
            "330f57d15f467157d3ea14360185dcc19e7733fdfe1befa2bd2a4f3af2298eb5"
        );
        assert_eq!(
            digest_of(|d| {
                std::fs::create_dir_all(d.join("src/lib")).unwrap();
                std::fs::write(d.join("src/lib/mod.txt"), "nested").unwrap();
            }),
            "790b6e2eb8c70dd16b901c897e0f6ef7593bc24c9a78ff9b6e0a0ad5e45b164d"
        );
        assert_eq!(
            digest_of(|d| std::fs::write(d.join("empty.txt"), "").unwrap()),
            "3ebad82cdbf4e756fe72d7dd5c21f3d8ca6cb4525b693270533c5baf6e1dd048"
        );
        assert_eq!(
            digest_of(|d| std::fs::create_dir_all(d.join("x/y")).unwrap()),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest_of(|d| std::os::unix::fs::symlink("target/x", d.join("l")).unwrap()),
            "b7c41d4372075afcd4a5721bc3fa851104a60af4274770671926a90803fd286e"
        );
    }

    #[test]
    fn names_sort_per_directory_by_bytes() {
        // `a/b` comes before `a-c`: the root holds `a` and `a-c`, and
        // `a` < `a-c`.
        let one = digest_of(|d| {
            std::fs::create_dir(d.join("a")).unwrap();
            std::fs::write(d.join("a/b"), "1").unwrap();
            std::fs::write(d.join("a-c"), "2").unwrap();
        });
        let manifest = format!(
            "a/b\0-:{}\na-c\0-:{}\n",
            hash::sha256_bytes(b"1"),
            hash::sha256_bytes(b"2")
        );
        assert_eq!(one, hash::sha256_bytes(manifest.as_bytes()));
    }
}
