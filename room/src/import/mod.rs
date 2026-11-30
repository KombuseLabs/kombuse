//! Initial project import with explicit exclusions and descriptor-bound source identity.
//! This saved-file copy is not a coherent live baseline or a process snapshot.
use room::rpc::{directory, invalid};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
/// SHA-256 in lowercase hex, incrementally.
struct Sha256(sha2::Sha256);
impl Sha256 {
    fn new() -> Self {
        use sha2::Digest;
        Self(sha2::Sha256::new())
    }
    fn update(&mut self, bytes: &[u8]) {
        use sha2::Digest;
        self.0.update(bytes);
    }
    fn finish(self) -> String {
        use sha2::Digest;
        format!("{:x}", self.0.finalize())
    }
}
/// SHA-256 of `bytes` in lowercase hex.
fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finish()
}
/// Where a cloned tree came from: the repository, the reference asked for,
/// and the commit and tree its clone run reported (`room::clone`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    /// The repository, `https://github.com/<owner>/<name>.git`.
    pub url: String,
    /// The branch, tag or commit asked for; absent: the default branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The commit checked out, as the clone run reported it.
    pub commit: String,
    /// The commit's tree object, as the clone run reported it.
    pub tree: String,
}
/// The import policy of a directory: [`EXCLUSIONS`] everywhere, and what
/// git would not track: the patterns of every `.gitignore` in the tree and
/// of `.git/info/exclude`, with git's precedence (the nearest file first). A
/// user's global excludes are not read: the copy must not depend on whose
/// computer it is made on.
pub const POLICY: &str = "room-import/2";
/// The import policy of a cloned tree: [`EXCLUSIONS`] but `.git`, which the
/// clone run made without hooks, and symbolic links kept as links when they
/// are relative and stay inside the tree.
pub const CLONE_POLICY: &str = "room-clone-import/1";
/// Private registration. The public projection contains only its label and digest.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// Absolute registered project path.
    pub path: PathBuf,
    /// Source filesystem identity.
    pub device: u64,
    /// Source root inode identity.
    pub inode: u64,
    /// Display label derived from the selected directory.
    pub label: String,
    /// Consumer source kind.
    pub kind: String,
    /// Where the tree came from, when it is a clone; its `.git` is then
    /// imported too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}
impl Source {
    /// Bind an owned directory by its filesystem identity.
    pub fn register(path: &Path, kind: &str) -> io::Result<Self> {
        let f = directory(path)?;
        let m = f.metadata()?;
        if m.uid() != unsafe { libc::geteuid() } {
            return Err(invalid("source root must be owned"));
        }
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.chars().any(char::is_control))
            .ok_or_else(|| invalid("select a named project directory"))?
            .to_string();
        Ok(Self {
            path: path.into(),
            device: m.dev(),
            inode: m.ino(),
            label,
            kind: kind.into(),
            origin: None,
        })
    }
    /// Reopen only the same registered directory, rejecting replacement.
    pub fn open(&self) -> io::Result<File> {
        let f = directory(&self.path)?;
        let m = f.metadata()?;
        if (m.dev(), m.ino(), m.uid()) != (self.device, self.inode, unsafe { libc::geteuid() }) {
            return Err(invalid("registered source identity changed"));
        }
        Ok(f)
    }
}
/// Shared import/export exclusions; patterns match one name at every depth.
pub const EXCLUSIONS: &[&str] = &[
    ".git",
    ".ssh",
    ".aws",
    ".azure",
    ".gnupg",
    ".kube",
    ".config",
    ".codex",
    ".claude",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".cache",
    ".venv",
    "venv",
    "__pycache__",
    ".npmrc",
    ".netrc",
    "credentials",
    "credentials.json",
    "secrets.json",
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "id_rsa*",
    "id_ed25519*",
];
/// The exclusions of a source with or without an origin: a clone keeps its
/// `.git`, a directory never does.
pub fn exclusions(origin: Option<&Origin>) -> impl Iterator<Item = &'static str> {
    patterns(origin.is_some())
}
fn patterns(clone: bool) -> impl Iterator<Item = &'static str> {
    EXCLUSIONS
        .iter()
        .copied()
        .filter(move |pattern| !(clone && *pattern == ".git"))
}
fn excluded(name: &str, clone: bool) -> bool {
    patterns(clone).any(|pattern| {
        if let Some(suffix) = pattern.strip_prefix('*') {
            name.ends_with(suffix)
        } else if let Some(prefix) = pattern.strip_suffix('*') {
            name.starts_with(prefix)
        } else {
            name == pattern
        }
    })
}
/// The target of the link `name` in `parent`, if it is one.
fn link_at(parent: &File, name: &str) -> io::Result<Option<String>> {
    let c = std::ffi::CString::new(name).map_err(|_| invalid("invalid source name"))?;
    let mut buf = vec![0u8; 4097];
    let n = unsafe {
        libc::readlinkat(
            parent.as_raw_fd(),
            c.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::EINVAL) => Ok(None),
            _ => Err(e),
        };
    }
    let n = n as usize;
    if n > 4096 {
        return Err(invalid("symbolic link target too long"));
    }
    buf.truncate(n);
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| invalid("symbolic link target must be UTF-8"))
}
/// Whether `target`, a link's at `path` (relative to the tree), is relative
/// and names something inside the tree.
fn inside(path: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        return false;
    }
    let mut depth = path.matches('/').count() as i64;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    true
}
fn open_at(parent: &File, name: &str) -> io::Result<File> {
    let name = std::ffi::CString::new(name).map_err(|_| invalid("invalid source name"))?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
/// The names in the directory `dir` is open on, read from that descriptor;
/// `taken` entries of the project's bound are used already.
#[cfg(target_os = "linux")]
fn names(dir: &File, taken: usize) -> io::Result<Vec<std::ffi::OsString>> {
    // /proc/self/fd names the already-open directory.
    let mut names = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        if names.len() + taken >= 4096 {
            return Err(invalid("project exceeds entry bound"));
        }
        names.push(entry?.file_name());
    }
    Ok(names)
}
/// The names in the directory `dir` is open on, read from that descriptor;
/// `taken` entries of the project's bound are used already. Without
/// `/proc`: a second descriptor of the same open directory is read as a
/// directory stream.
#[cfg(not(target_os = "linux"))]
fn names(dir: &File, taken: usize) -> io::Result<Vec<std::ffi::OsString>> {
    use std::os::unix::ffi::OsStringExt;
    struct Stream(*mut libc::DIR);
    impl Drop for Stream {
        fn drop(&mut self) {
            // Closes the stream and the descriptor it owns.
            unsafe { libc::closedir(self.0) };
        }
    }
    let fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(error);
    }
    let stream = Stream(stream);
    // The two descriptors share one position: start at the first entry.
    unsafe { libc::rewinddir(stream.0) };
    let mut names = Vec::new();
    loop {
        // readdir reports an error only through errno, so it is cleared first.
        unsafe { *libc::__error() = 0 };
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error().unwrap_or(0) != 0 {
                return Err(error);
            }
            return Ok(names);
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        if names.len() + taken >= 4096 {
            return Err(invalid("project exceeds entry bound"));
        }
        names.push(std::ffi::OsString::from_vec(name.to_vec()));
    }
}
/// The largest ignore file read; a larger one fails the import.
const MAX_IGNORE_FILE: u64 = 1024 * 1024;
/// The ignore files in force while a directory is walked, the nearest last.
type Ignores = Vec<ignore::gitignore::Gitignore>;
/// The patterns of the ignore file `name` in `dir` (relative path
/// `relative`), if it is a regular file; a link or a directory there is
/// not followed and counts as none.
fn ignore_file(
    dir: &File,
    name: &str,
    relative: &str,
) -> io::Result<Option<ignore::gitignore::Gitignore>> {
    match link_at(dir, name) {
        Ok(None) => {}
        Ok(Some(_)) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let file = match open_at(dir, name) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > MAX_IGNORE_FILE {
        return Err(invalid("project ignore file exceeds 1 MiB"));
    }
    let mut text = String::new();
    Read::by_ref(&mut &file)
        .take(MAX_IGNORE_FILE)
        .read_to_string(&mut text)
        .map_err(|_| invalid("project ignore file must be UTF-8"))?;
    let mut builder = ignore::gitignore::GitignoreBuilder::new(virtual_path(relative));
    for line in text.lines() {
        // A pattern git would not take is left out, as git leaves it out.
        let _ = builder.add_line(None, line);
    }
    builder
        .build()
        .map(Some)
        .map_err(|_| invalid("project ignore file cannot be read"))
}
/// `relative` under a fixed root: the matchers see the same paths on every
/// computer.
fn virtual_path(relative: &str) -> std::path::PathBuf {
    if relative.is_empty() {
        "/project".into()
    } else {
        format!("/project/{relative}").into()
    }
}
/// Whether the ignore files in force ignore `path`: the nearest file that
/// has a pattern for it decides, as in git.
fn ignored(ignores: &Ignores, path: &str, is_dir: bool) -> bool {
    let full = virtual_path(path);
    for matcher in ignores.iter().rev() {
        let m = matcher.matched(&full, is_dir);
        if m.is_ignore() {
            return true;
        }
        if m.is_whitelist() {
            return false;
        }
    }
    false
}
/// Saved-file import evidence and explicit exclusions.
#[derive(Default, Serialize, Deserialize, Clone)]
pub struct Report {
    /// Import policy identifier.
    pub policy: String,
    /// Relative paths excluded without opening their contents.
    pub excluded: Vec<String>,
    /// Copied regular-file count.
    pub files: usize,
    /// Total copied file bytes.
    pub bytes: u64,
    /// Symbolic links kept as links ([`CLONE_POLICY`] only).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub links: usize,
    /// Digest in the import policy format, independent of the Microvm tree format.
    pub tree_sha256: String,
    /// The clone's origin, for [`CLONE_POLICY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}
fn is_zero(n: &usize) -> bool {
    *n == 0
}
/// Walk the same descriptor whose identity was checked; the private output is frozen once.
pub fn copy(source: &Source, target: &Path) -> io::Result<Report> {
    let root = source.open()?;
    std::fs::create_dir(target)?;
    let clone = source.origin.is_some();
    let mut report = Report {
        policy: if clone { CLONE_POLICY } else { POLICY }.into(),
        origin: source.origin.clone(),
        ..Default::default()
    };
    let mut hash = Sha256::new();
    let mut entries = 0;
    #[allow(clippy::too_many_arguments)]
    fn walk(
        clone: bool,
        dir: &File,
        out: &Path,
        relative: &str,
        depth: usize,
        entries: &mut usize,
        r: &mut Report,
        hash: &mut Sha256,
        ignores: &mut Ignores,
    ) -> io::Result<()> {
        if depth > 32 {
            return Err(invalid("project exceeds depth bound"));
        }
        // A directory's own .gitignore applies below it, before its parents'.
        let own = if clone {
            None
        } else {
            ignore_file(dir, ".gitignore", relative)?
        };
        let pushed = own.is_some();
        if let Some(own) = own {
            ignores.push(own);
        }
        // The names come from the already-open directory. Child opens are relative to
        // that same FD, not to the original mutable pathname.
        let mut names = names(dir, *entries)?;
        names.sort();
        for name in names {
            *entries += 1;
            if *entries > 4096 {
                return Err(invalid("project exceeds entry bound"));
            }
            let name = name
                .to_str()
                .ok_or_else(|| invalid("project filename must be UTF-8"))?;
            if name.is_empty() || name.contains(['\\', ':']) || name.chars().any(char::is_control) {
                return Err(invalid("unsupported project filename"));
            }
            let path = if relative.is_empty() {
                name.to_string()
            } else {
                format!("{relative}/{name}")
            };
            if path.len() > 1024 {
                return Err(invalid("project path too long"));
            }
            if excluded(name, clone) {
                r.excluded.push(path);
                continue;
            }
            let link = link_at(dir, name)?;
            // The type decides patterns that end in `/`; a link is no directory.
            let opened = if link.is_none() {
                Some(open_at(dir, name)?)
            } else {
                None
            };
            let is_dir = match &opened {
                Some(file) => file.metadata()?.is_dir(),
                None => false,
            };
            if !clone && ignored(ignores, &path, is_dir) {
                r.excluded.push(path);
                continue;
            }
            if let Some(target) = link {
                if !clone {
                    return Err(invalid(&format!(
                        "project contains a symbolic link: {path}"
                    )));
                }
                if !inside(&path, &target) {
                    return Err(invalid(&format!(
                        "symbolic link {path} points outside the project"
                    )));
                }
                std::os::unix::fs::symlink(&target, out.join(name))?;
                hash.update(path.as_bytes());
                hash.update(b"\0l:");
                hash.update(target.as_bytes());
                hash.update(b"\n");
                r.links += 1;
                continue;
            }
            let mut file = opened.ok_or_else(|| invalid("project entry vanished"))?;
            let before = file.metadata()?;
            if before.is_dir() {
                std::fs::create_dir(out.join(name))?;
                walk(
                    clone,
                    &file,
                    &out.join(name),
                    &path,
                    depth + 1,
                    entries,
                    r,
                    hash,
                    ignores,
                )?;
                File::open(out.join(name))?.sync_all()?;
            } else if before.is_file() {
                if before.len() > 268435456 - r.bytes {
                    return Err(invalid("project exceeds 256 MiB"));
                }
                let mut b = Vec::new();
                Read::by_ref(&mut file)
                    .take(268435457 - r.bytes)
                    .read_to_end(&mut b)?;
                let after = file.metadata()?;
                if b.len() as u64 != before.len()
                    || before.len() != after.len()
                    || before.mtime_nsec() != after.mtime_nsec()
                    || before.mtime() != after.mtime()
                    || before.ctime() != after.ctime()
                    || before.ctime_nsec() != after.ctime_nsec()
                {
                    return Err(invalid("project changed during import"));
                }
                let exec = before.mode() & 0o111 != 0;
                let mut dst = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(if exec { 0o755 } else { 0o644 })
                    .open(out.join(name))?;
                dst.write_all(&b)?;
                dst.sync_all()?;
                let digest = sha256_bytes(&b);
                hash.update(path.as_bytes());
                hash.update(if exec { b"\0x:" } else { b"\0-:" });
                hash.update(digest.as_bytes());
                hash.update(b"\n");
                r.files += 1;
                r.bytes += b.len() as u64;
            } else {
                return Err(invalid("project contains unsupported special file"));
            }
        }
        if pushed {
            ignores.pop();
        }
        Ok(())
    }
    // .git/info/exclude below every .gitignore; .git itself is never copied.
    let mut ignores = Ignores::new();
    if !clone
        && let Ok(git) = open_at(&root, ".git")
        && git.metadata()?.is_dir()
        && let Ok(info) = open_at(&git, "info")
        && info.metadata()?.is_dir()
        && let Some(exclude) = ignore_file(&info, "exclude", "")?
    {
        ignores.push(exclude);
    }
    walk(
        clone,
        &root,
        target,
        "",
        0,
        &mut entries,
        &mut report,
        &mut hash,
        &mut ignores,
    )?;
    report.tree_sha256 = hash.finish();
    File::open(target)?.sync_all()?;
    File::open(target.parent().unwrap())?.sync_all()?;
    Ok(report)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn what_git_ignores_is_left_out_with_gits_precedence() {
        let t = room::test_dir();
        let p = t.path().join("project");
        let files: &[(&str, &str)] = &[
            (
                ".gitignore",
                "*.log\n.turbo/\nbuild-out\n!keep.log\n# a comment\n",
            ),
            ("a.log", "x"),
            ("keep.log", "x"),
            (".turbo/cache/blob", "x"),
            ("turbo-file/.turbo", "a file, not a directory"),
            ("build-out/x", "x"),
            ("app/.gitignore", "!b.log\nlocal/\n"),
            ("app/b.log", "x"),
            ("app/c.log", "x"),
            ("app/local/x", "x"),
            ("app/src/main.rs", "fn main() {}"),
            (".git/info/exclude", "scratch\n"),
            ("scratch", "x"),
        ];
        for (path, text) in files {
            let f = p.join(path);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, text).unwrap();
        }
        let source = Source::register(&p, "project").unwrap();
        let r = copy(&source, &t.path().join("copy")).unwrap();
        assert_eq!(r.policy, POLICY);
        let mut excluded = r.excluded.clone();
        excluded.sort();
        assert_eq!(
            excluded,
            [
                ".git",
                ".turbo",
                "a.log",
                "app/c.log",
                "app/local",
                "build-out",
                "scratch"
            ]
        );
        let copied = |path: &str| t.path().join("copy").join(path).exists();
        for kept in [
            ".gitignore",
            "keep.log",
            "turbo-file/.turbo",
            "app/b.log",
            "app/src/main.rs",
        ] {
            assert!(copied(kept), "{kept}");
        }
    }

    #[test]
    fn an_ignore_file_behind_a_link_is_not_read() {
        let t = room::test_dir();
        let p = t.path().join("project");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(t.path().join("outside"), "*\n").unwrap();
        std::os::unix::fs::symlink(t.path().join("outside"), p.join(".gitignore")).unwrap();
        std::fs::write(p.join("a"), "x").unwrap();
        let source = Source::register(&p, "project").unwrap();
        // The link itself fails the import, as every link in a directory does;
        // it is never read as patterns.
        assert!(copy(&source, &t.path().join("copy")).is_err());
    }

    #[test]
    fn root_replacement_and_explicit_exclusions() {
        let t = room::test_dir();
        let p = t.path().join("project");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("hello.txt"), b"safe").unwrap();
        std::fs::write(p.join(".env"), b"excluded-secret").unwrap();
        let s = Source::register(&p, "project").unwrap();
        let r = copy(&s, &t.path().join("copy")).unwrap();
        assert_eq!(r.excluded, vec![".env"]);
        assert!(!t.path().join("copy/.env").exists());
        std::fs::rename(&p, t.path().join("old")).unwrap();
        std::fs::create_dir(&p).unwrap();
        assert!(s.open().is_err());
    }
    #[test]
    fn a_clone_keeps_its_git_directory() {
        let t = room::test_dir();
        let p = t.path().join("project");
        std::fs::create_dir_all(p.join(".git/objects")).unwrap();
        std::fs::write(p.join(".git/HEAD"), b"ref\n").unwrap();
        std::fs::write(p.join(".env"), b"excluded-secret").unwrap();
        std::fs::write(p.join("main.rs"), b"fn main() {}").unwrap();
        let directory = Source::register(&p, "project").unwrap();
        let r = copy(&directory, &t.path().join("directory")).unwrap();
        assert_eq!((r.policy.as_str(), r.origin), (POLICY, None));
        assert_eq!(r.excluded, vec![".env", ".git"]);
        let origin = Origin {
            url: "https://github.com/owner/name.git".into(),
            reference: None,
            commit: "1".repeat(40),
            tree: "2".repeat(40),
        };
        let mut clone = directory.clone();
        clone.origin = Some(origin.clone());
        let r = copy(&clone, &t.path().join("clone")).unwrap();
        assert_eq!((r.policy.as_str(), r.origin), (CLONE_POLICY, Some(origin)));
        assert_eq!(r.excluded, vec![".env"]);
        assert!(t.path().join("clone/.git/HEAD").exists());
        assert!(!t.path().join("clone/.env").exists());
        assert!(exclusions(None).any(|p| p == ".git"));
    }
    #[test]
    fn a_clone_keeps_links_inside_its_tree_and_a_directory_refuses_them() {
        let t = room::test_dir();
        let p = t.path().join("project");
        std::fs::create_dir_all(p.join("pkg/brew")).unwrap();
        std::fs::create_dir(p.join(".git")).unwrap();
        std::fs::write(p.join("pkg/brew/f.rb"), b"x").unwrap();
        std::os::unix::fs::symlink("pkg/brew", p.join("Formula")).unwrap();
        std::os::unix::fs::symlink("../brew/f.rb", p.join("pkg/brew/again")).unwrap();
        let directory = Source::register(&p, "project").unwrap();
        let err = copy(&directory, &t.path().join("d")).err().unwrap();
        assert!(err.to_string().contains("symbolic link: Formula"), "{err}");
        let mut clone = directory.clone();
        clone.origin = Some(Origin {
            url: "https://github.com/owner/name.git".into(),
            reference: None,
            commit: "1".repeat(40),
            tree: "2".repeat(40),
        });
        let r = copy(&clone, &t.path().join("c")).unwrap();
        assert_eq!((r.links, r.files), (2, 1));
        assert_eq!(
            std::fs::read_link(t.path().join("c/Formula")).unwrap(),
            Path::new("pkg/brew")
        );
        for (path, target) in [
            ("x", "../out"),
            ("x", "/etc/passwd"),
            ("a/b", "../../.."),
            ("x", ""),
        ] {
            assert!(!inside(path, target), "{path} -> {target}");
        }
        assert!(inside("a/b", "../c") && inside("a", "./b/../c"));
        std::os::unix::fs::symlink("../outside", p.join("escape")).unwrap();
        let err = copy(&clone, &t.path().join("e")).err().unwrap();
        assert!(err.to_string().contains("outside"), "{err}");
    }
}
